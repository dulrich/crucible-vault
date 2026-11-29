//! `auto_file` tests (plan auto-intake-sprint WP-5): synthetic temp vaults (`*.example` hosts,
//! invented text) through [`StepEnv`]; never the network, never the live vault.

use std::sync::Mutex;

use cv_actions::Step;
use cv_protocol::TrackerOutcome;
use cv_state::TrackerItem;
use cv_vault::test_support::LiveFixture;
use serde_json::{Map, Value};

use super::auto_file::host_row;
use crate::steps::testkit::{StepEnv, active, config_of, example_config};
use crate::steps::{ChildSpawner, StepOutcome, execute};

const SOURCES: &str = r#"
[[blog]]
name = "Paid Blog"
link = "https://www.paid.example/feed"
paywall_markers = ["Subscribe to keep reading"]

[[blog]]
name = "Plain Blog"
link = "https://plain.example/feed"

[[blog]]
name = "Letter Blog"
link = "https://letter.example/feed"

[[newsletter]]
name = "Letter"
from = ["@letter.example"]
blog = "Letter Blog"
kind = "news"

[[newsletter]]
name = "Beehive"
short = "Bee"
hosts = ["bee.example"]
kind = "news"

[[serial]]
name = "Odd"
prefix = ["https://saga.example/odd/"]
kind = "not-a-kind"

[[serial]]
name = "The Saga"
prefix = ["https://saga.example/"]
kind = "fanfic"

[[serial]]
name = "Ann Posts"
short = "Ann P"
author = "Ann Poster"
prefix = ["https://posts.example/"]
kind = "post"
"#;

/// Records the children a step spawns.
#[derive(Default)]
struct Rec(
    Mutex<Vec<(String, Map<String, Value>)>>,
    Mutex<Vec<String>>,
    Mutex<Vec<String>>,
);

impl ChildSpawner for Rec {
    fn spawn_child(&self, id: &str, params: Map<String, Value>) -> Result<String, String> {
        let mut v = self.0.lock().unwrap();
        v.push((id.to_owned(), params));
        Ok(format!("job-{}", v.len()))
    }

    fn spawn_child_at(
        &self,
        id: &str,
        _: Map<String, Value>,
        path: &str,
    ) -> Result<String, String> {
        let mut v = self.1.lock().unwrap();
        v.push(format!("{id}@{path}"));
        Ok(format!("enrich-{}", v.len()))
    }
}

/// Filing goes through the stage seam (plan intake-stage-jobs WP-4): an admission is recorded with
/// the children, as `(action, params)`.
impl crate::steps::StageAdmitter for Rec {
    fn admit_stage(
        &self,
        id: &str,
        path: &str,
        params: Map<String, Value>,
    ) -> Result<crate::steps::Admission, String> {
        if id != "file-as-kind" {
            self.2.lock().unwrap().push(format!("{id}@{path}"));
            return Ok(crate::steps::Admission::Inserted("stage".into()));
        }
        let mut v = self.0.lock().unwrap();
        v.push((id.to_owned(), params));
        Ok(crate::steps::Admission::Inserted(format!(
            "job-{}",
            v.len()
        )))
    }
}

impl Rec {
    /// The `spawn_child_at` calls, as `action@path`.
    fn enriched(&self) -> Vec<String> {
        self.1.lock().unwrap().clone()
    }

    /// The stage admissions other than filing, as `action@path`.
    fn staged(&self) -> Vec<String> {
        self.2.lock().unwrap().clone()
    }

    fn kinds(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(id, p)| format!("{id}:{}", p["kind"].as_str().unwrap_or("")))
            .collect()
    }
}

fn world(files: &[(&str, String)]) -> StepEnv {
    let ex = |n: &str| -> String {
        std::fs::read_to_string(format!(
            "{}/../../config/examples/{n}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    };
    let (actions, kinds, captures, agents, providers) = (
        ex("actions.toml"),
        ex("kinds.toml"),
        ex("captures.toml"),
        ex("agents.toml"),
        ex("providers.toml"),
    );
    let config = config_of(&[
        ("actions.toml", &actions),
        ("kinds.toml", &kinds),
        ("captures.toml", &captures),
        ("agents.toml", &agents),
        ("providers.toml", &providers),
        ("sources.toml", SOURCES),
    ]);
    let action = config.action("clip-auto-file").unwrap().clone();
    let fx = LiveFixture::new(files.iter().map(|(p, t)| (*p, t.clone())));
    StepEnv::new(fx, config, action)
}

fn run(e: &StepEnv, clip: &str, rec: &Rec) -> StepOutcome {
    let step = Step::from_table("type = \"auto_file\"".parse().unwrap()).unwrap();
    let mut ctx = e.ctx();
    let context = active(clip);
    ctx.context = &context;
    ctx.children = rec;
    ctx.admitter = rec;
    execute(&step, &mut ctx).unwrap()
}

fn words(prefix: &str, from: usize, n: usize) -> String {
    (from..from + n)
        .map(|i| format!("{prefix}{i}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn doc(fm: &str, body: &str) -> String {
    format!("---\n{fm}---\n\n{body}\n")
}

fn var<'a>(o: &'a StepOutcome, k: &str) -> Option<&'a str> {
    o.vars.get(k).and_then(Value::as_str)
}

fn trashed(e: &StepEnv) -> bool {
    e.vault().join(".trash").exists()
}

fn row(e: &StepEnv, key: &str, path: &str, url: &str) {
    e.state
        .lock()
        .unwrap()
        .insert_tracker_item(&TrackerItem {
            source_kind: "blog".into(),
            source_key: key.into(),
            item_id: url.into(),
            title: "T".into(),
            url: url.into(),
            first_seen_ms: 1,
            day: "2026-10-01".into(),
            outcome: TrackerOutcome::Note,
            score: None,
            full_body: Some(true),
            note_path: Some(path.into()),
            source_name: None,
            duration_s: None,
            word_count: None,
            access: None,
            complete: Some(false),
            full_word_count: None,
        })
        .unwrap();
}

#[test]
fn sole_clip_is_new_and_never_self_matched() {
    let clip = doc("source: https://solo.example/a\n", &words("s", 0, 40));
    let e = world(&[("Clippings/Solo.md", clip)]);
    let rec = Rec::default();
    let o = run(&e, "Clippings/Solo.md", &rec);
    assert_eq!(var(&o, "action"), Some("new"));
    assert!(var(&o, "target").is_none() && var(&o, "kind").is_none());
    assert!(e.read("Clippings/Solo.md").is_some());
    assert!(rec.kinds().is_empty());
    // Left in place: its stages are admitted in place, never a `clip-enrich` child (WP-4).
    assert!(rec.enriched().is_empty());
    assert!(o.vars.get("admitted").is_some_and(Value::is_u64));
    assert!(
        rec.staged()
            .iter()
            .all(|s| s.ends_with("@Clippings/Solo.md"))
    );
}

#[test]
fn contained_clip_of_an_indexed_note_is_trashed_and_the_target_untouched() {
    let body = words("c", 0, 60);
    let orig = doc("source: https://dup.example/post\n", &body);
    let clip = doc("source: https://dup.example/post?utm_source=feed\n", &body);
    let e = world(&[("Notes/Orig.md", orig.clone()), ("Clippings/Dup.md", clip)]);
    let rec = Rec::default();
    let o = run(&e, "Clippings/Dup.md", &rec);
    assert_eq!(var(&o, "action"), Some("merged"));
    assert_eq!(var(&o, "target"), Some("Notes/Orig.md"));
    assert!(e.read("Clippings/Dup.md").is_none());
    assert!(trashed(&e));
    assert_eq!(e.read("Notes/Orig.md").unwrap(), orig);
    assert!(rec.kinds().is_empty());
    // The trashed clip is not enriched, nor the unchanged target.
    assert!(rec.enriched().is_empty());
}

#[test]
fn fuller_clip_replaces_a_stub_and_ticks_only_when_complete() {
    for (marker, ticked) in [(false, true), (true, false)] {
        let stub = doc(
            "source: https://www.paid.example/p/deep\ncomplete: false\n",
            &words("p", 0, 30),
        );
        let mut full = words("p", 0, 120);
        if marker {
            full.push_str(" Subscribe to keep reading");
        }
        let clip = doc("source: https://www.paid.example/p/deep?ref=x\n", &full);
        let e = world(&[("Notes/Stub.md", stub), ("Clippings/Full.md", clip)]);
        row(
            &e,
            "https://www.paid.example/feed",
            "Notes/Stub.md",
            "https://www.paid.example/p/deep",
        );
        let rec = Rec::default();
        let o = run(&e, "Clippings/Full.md", &rec);
        assert_eq!(var(&o, "action"), Some("replaced"), "marker={marker}");
        let t = e.read("Notes/Stub.md").unwrap();
        assert!(t.contains("p119") && t.contains("complete:"), "{t}");
        assert!(e.read("Clippings/Full.md").is_none());
        assert!(rec.kinds().is_empty(), "replaced files nothing");
        // The target took the clip's body: it is the one enriched.
        assert!(rec.enriched().is_empty(), "admitted, never clip-enrich");
        let db = e.state.lock().unwrap();
        let st = db
            .tracker_item_status(
                "blog",
                "https://www.paid.example/feed",
                "https://www.paid.example/p/deep",
            )
            .unwrap()
            .flatten();
        assert_eq!(st == Some('x'), ticked, "marker={marker}");
    }
}

#[test]
fn identity_match_without_containment_keeps_the_clip_with_duplicate_of() {
    let orig = doc("source: https://other.example/p\n", &words("a", 0, 50));
    let clip = doc("source: https://other.example/p#frag\n", &words("z", 0, 50));
    let e = world(&[("Notes/Orig.md", orig), ("Clippings/Other.md", clip)]);
    let rec = Rec::default();
    let o = run(&e, "Clippings/Other.md", &rec);
    assert_eq!(var(&o, "action"), Some("duplicate"));
    let t = e.read("Clippings/Other.md").expect("kept");
    assert!(t.contains("duplicate-of: \"[[Notes/Orig]]\""), "{t}");
    assert!(rec.kinds().is_empty(), "no kind matches other.example");
    assert!(rec.enriched().is_empty(), "admitted, never clip-enrich");
}

/// Round 11 Decision 4: `[[serial]]` rows (config order) file a matching clip as their `kind`
/// with their publication (any kind); a row whose kind is undefined is skipped and matching
/// continues; a clip matching no row files by the later rules or not at all.
#[test]
fn serial_rows_file_the_clip_with_their_kind_and_publication() {
    type Case = (
        &'static str,
        &'static str,
        Option<(&'static str, &'static str)>,
    );
    let cases: [Case; 5] = [
        (
            "https://saga.example/ch1",
            "Ann",
            Some(("fanfic", "The Saga")),
        ),
        // The undefined-kind row matches first and is skipped; The Saga still matches.
        (
            "https://saga.example/odd/1",
            "Ann",
            Some(("fanfic", "The Saga")),
        ),
        (
            "https://posts.example/a",
            "\"[[Ann Poster|AP]]\"",
            Some(("post", "Ann P")),
        ),
        // A prefix decides alone (plan round-12 Decision 7): the row's author is not consulted.
        ("https://posts.example/a", "Bob", Some(("post", "Ann P"))),
        ("https://nowhere.example/a", "\"[[Ann Poster]]\"", None),
    ];
    for (url, author, want) in cases {
        let clip = doc(
            &format!("source: {url}\nauthor:\n  - {author}\n"),
            &words("k", 0, 30),
        );
        let e = world(&[("Clippings/Ch1.md", clip)]);
        let rec = Rec::default();
        let o = run(&e, "Clippings/Ch1.md", &rec);
        let t = e.read("Clippings/Ch1.md").expect("never moved by the step");
        match want {
            Some((kind, publication)) => {
                assert_eq!(rec.kinds(), [format!("file-as-kind:{kind}")], "{url}");
                assert_eq!(var(&o, "kind"), Some(kind), "{url}");
                assert!(t.contains(&format!("publication: {publication}\n")), "{t}");
            }
            None => {
                assert!(rec.kinds().is_empty(), "{url} {author}");
                assert!(!t.contains("publication"), "{t}");
            }
        }
    }
}

/// Round 11 Decision 7 (step 2b): a `[[newsletter]]` row's `hosts` files a clip as that row's
/// kind with its publication, with no `[[blog]]` row.
#[test]
fn newsletter_hosts_file_the_clip_as_that_rows_kind() {
    let clip = doc("source: https://www.bee.example/p/1\n", &words("b", 0, 30));
    let e = world(&[("Clippings/B.md", clip)]);
    let rec = Rec::default();
    run(&e, "Clippings/B.md", &rec);
    assert_eq!(rec.kinds(), ["file-as-kind:news"]);
    let t = e.read("Clippings/B.md").unwrap();
    assert!(t.contains("publication: Bee\n"), "{t}");
}

#[test]
fn blog_newsletter_and_hosts_rules_pick_the_kind() {
    let cases = [
        ("https://plain.example/p/1", Some("file-as-kind:blog")),
        ("https://letter.example/p/1", Some("file-as-kind:news")),
        (
            "https://archiveofourown.org/works/1",
            Some("file-as-kind:fanfic"),
        ),
        (
            "https://www.fanfiction.net/s/1",
            Some("file-as-kind:fanfic"),
        ),
        ("https://nowhere.example/x", None),
    ];
    for (url, want) in cases {
        let clip = doc(&format!("source: {url}\n"), &words("h", 0, 30));
        let e = world(&[("Clippings/H.md", clip)]);
        let rec = Rec::default();
        run(&e, "Clippings/H.md", &rec);
        assert_eq!(
            rec.kinds(),
            want.map(str::to_owned).into_iter().collect::<Vec<_>>(),
            "{url}"
        );
        assert!(e.read("Clippings/H.md").is_some());
        // No `clip-enrich` child either way (WP-4): a filed clip is admitted by `file-as-kind` on
        // the moved path, an unfiled one in place.
        assert!(rec.enriched().is_empty(), "{url}");
    }
}

#[test]
fn clip_without_source_or_frontmatter_stays_and_missing_note_succeeds() {
    let e = world(&[("Clippings/Bare.md", "just text\n".to_owned())]);
    let rec = Rec::default();
    assert_eq!(
        var(&run(&e, "Clippings/Bare.md", &rec), "action"),
        Some("new")
    );
    assert_eq!(
        var(&run(&e, "Clippings/Gone.md", &rec), "action"),
        Some("missing")
    );
    assert!(rec.kinds().is_empty());
}

#[test]
fn non_note_target_is_a_noop_not_an_error() {
    let e = world(&[("Clippings/pic.webp", String::new())]);
    let rec = Rec::default();
    let out = run(&e, "Clippings/pic.webp", &rec);
    assert_eq!(var(&out, "action"), Some("skipped"));
    assert!(rec.kinds().is_empty());
}

#[test]
fn machine_folder_copy_is_skipped_and_nothing_is_trashed() {
    let body = words("m", 0, 60);
    let orig = doc("source: https://dup.example/post\n", &body);
    let copy = doc(
        "source: https://dup.example/post\ntags:\n  - clippings\n",
        &body,
    );
    let e = world(&[
        ("Notes/Orig.md", orig.clone()),
        ("_raw_transcript/Copy.md", copy.clone()),
    ]);
    let rec = Rec::default();
    let o = run(&e, "_raw_transcript/Copy.md", &rec);
    assert_eq!(var(&o, "action"), Some("skipped"));
    assert_eq!(e.read("_raw_transcript/Copy.md").unwrap(), copy);
    assert_eq!(e.read("Notes/Orig.md").unwrap(), orig);
    assert!(!trashed(&e));
    assert!(rec.kinds().is_empty() && rec.enriched().is_empty());
}

#[test]
fn host_row_matches_blog_and_newsletter() {
    let c = config_of(&[("sources.toml", SOURCES)]);
    let s = c.sources();
    let r = host_row("letter.example", s, &[]).unwrap();
    assert_eq!(r.kind.as_deref(), Some("news"));
    assert_eq!(
        host_row("paid.example", s, &[]).unwrap().markers,
        ["Subscribe to keep reading"]
    );
    assert!(host_row("nope.example", s, &[]).is_none());
}

#[test]
fn filing_first_clip_images_only_files_and_enrichment_is_one_serialized_job() {
    use cv_actions::{Starter, StepKind};
    let c = example_config();
    let auto = c.armed("clip-auto-file").expect("armed");
    assert!(
        auto.starters
            .iter()
            .all(|s| !matches!(s, Starter::Event { .. })),
        "clip-auto-file has no event starter"
    );
    // Plan intake-stage-jobs WP-4: both kept ids are admission; filing runs as `stage-file`.
    let kinds: Vec<StepKind> = auto.steps.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [StepKind::IntakeAdmit]);
    let images = c.armed("clip-images").expect("armed");
    let kinds: Vec<StepKind> = images.steps.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [StepKind::IntakeAdmit]);
    let file = c.armed("stage-file").expect("armed");
    assert_eq!(file.steps[0].kind, StepKind::AutoFile);
    // (2) a filed clip's next stages are admitted by file-as-kind's last step, after the move
    // (plan intake-stage-jobs WP-4 replaced the `clip-enrich` hand-off).
    let file = c.armed("file-as-kind").expect("armed");
    assert_eq!(file.steps[0].kind, StepKind::Move);
    assert_eq!(file.steps.last().unwrap().kind, StepKind::IntakeAdmit);
    // (3) one job localizes then describes, under the shared key.
    let enrich = c.armed("clip-enrich").expect("armed");
    let kinds: Vec<StepKind> = enrich.steps.iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds,
        [
            StepKind::Localize,
            StepKind::ImageDescribe,
            StepKind::YtMetadata,
            StepKind::YtClipTidy,
            StepKind::YtChannelEnrich,
            StepKind::TranscriptRefine,
            StepKind::IntakeEnrich,
            StepKind::SearchUpsert,
        ]
    );
    let keys = enrich
        .resources
        .derive(Some("A/b.md"), &Map::new())
        .unwrap();
    assert!(keys.iter().any(|k| k == "clip::enrich"), "{keys:?}");
    assert!(
        StepKind::AutoFile
            .intrinsic_resource_keys()
            .contains(&cv_actions::INTAKE_IDENTITY_KEY)
    );
}

#[test]
fn kinds_hosts_key_parses_and_rejects_non_strings() {
    let c = example_config();
    let fanfic = c.table("kinds.toml")["kinds"]["fanfic"].as_table().unwrap();
    let hosts = crate::steps::params::get_str_list(fanfic, "hosts").unwrap();
    assert!(hosts.contains(&"www.fanfiction.net".to_owned()));
    let step = Step::from_table("type = \"move\"\nkind = \"x\"".parse().unwrap()).unwrap();
    let bad = config_of(&[(
        "kinds.toml",
        "[kinds.x]\ntags = [\"x\"]\nfolder = \"f\"\nhosts = [\"a.example\"]\n",
    )]);
    assert!(crate::steps::validate(&step, &bad).is_ok());
    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "kinds.toml".to_owned(),
        Some("[kinds.x]\nhosts = 5\n".to_owned()),
    );
    let mut c2 = cv_actions::ConfigSet::new();
    c2.reload(&files, &crate::steps::validate);
    assert!(crate::steps::validate(&step, &c2).is_err());
}

fn day_clip_path(name: &str) -> String {
    format!("daily/day/{}/{name}", crate::steps::testkit::today())
}

/// WP-5b: a clip already in its kind's folder with the kind's tags is not filed again, and a
/// re-run changes nothing (no child, no trash, identical bytes).
#[test]
fn clip_already_in_its_kind_folder_is_a_noop_and_rerun_is_stable() {
    let p = day_clip_path("Ch1.md");
    let clip = doc(
        "source: https://www.fanfiction.net/s/1\ntags:\n  - clippings\n  - fanfic\n",
        &words("k", 0, 30),
    );
    let e = world(&[(p.as_str(), clip.clone())]);
    for _ in 0..2 {
        let rec = Rec::default();
        let o = run(&e, &p, &rec);
        assert!(rec.kinds().is_empty(), "no child");
        assert_eq!(var(&o, "kind"), Some("fanfic"));
        assert_eq!(var(&o, "filed"), Some("already"));
        assert_eq!(var(&o, "action"), Some("new"));
        assert!(var(&o, "child_job_id").is_none());
        assert!(!trashed(&e));
        assert_eq!(e.read(&p).as_deref(), Some(clip.as_str()));
        // Already filed: admitted where it sits, never a `clip-enrich` child.
        assert!(rec.enriched().is_empty());
    }
}

/// Plan round-16 WP-5 (4): the dedup verdict is the same whether the clip's images are still
/// remote (markdown alt text + URL) or already localized (wiki embed), through both the
/// containment check (`merged` vs `duplicate`) and the supersede engine (`replaced`).
#[test]
fn dedup_verdicts_ignore_remote_vs_localized_image_embeds() {
    let alt = words("alt", 0, 40);
    let remote = format!("![{alt}](https://cdn.example/img/a.png)");
    let local = "![[attachments/clip/a.png]]".to_owned();
    // Containment: a target holding the localized text; the clip still has its remote image. The
    // long alt text alone would drop containment below the threshold if it counted.
    for clip_img in [&remote, &local] {
        let body = words("c", 0, 30);
        let orig = doc(
            "source: https://dup.example/post\n",
            &format!("{body}\n\n{local}\n"),
        );
        let clip = doc(
            "source: https://dup.example/post?utm_source=feed\n",
            &format!("{body}\n\n{clip_img}\n"),
        );
        let e = world(&[("Notes/Orig.md", orig), ("Clippings/Dup.md", clip)]);
        let rec = Rec::default();
        let o = run(&e, "Clippings/Dup.md", &rec);
        assert_eq!(var(&o, "action"), Some("merged"), "{clip_img}");
    }
    // Supersede: a fuller clip replaces a stub; the real body (remote image included) is written.
    for clip_img in [&remote, &local] {
        let stub = doc(
            "source: https://www.paid.example/p/deep\ncomplete: false\n",
            &format!("{}\n\n{local}\n", words("p", 0, 30)),
        );
        let full = format!(
            "{}\n\n{clip_img}\n\n{}",
            words("p", 0, 30),
            words("p", 30, 90)
        );
        let clip = doc("source: https://www.paid.example/p/deep?ref=x\n", &full);
        let e = world(&[("Notes/Stub.md", stub), ("Clippings/Full.md", clip)]);
        row(
            &e,
            "https://www.paid.example/feed",
            "Notes/Stub.md",
            "https://www.paid.example/p/deep",
        );
        let rec = Rec::default();
        let o = run(&e, "Clippings/Full.md", &rec);
        assert_eq!(var(&o, "action"), Some("replaced"), "{clip_img}");
        let t = e.read("Notes/Stub.md").unwrap();
        assert!(t.contains(clip_img.as_str()), "body written unchanged: {t}");
    }
}

/// WP-5b: in the folder but missing a kind tag (or tagged but elsewhere) still files.
#[test]
fn clip_in_folder_without_the_kind_tag_or_tagged_elsewhere_still_files() {
    let p = day_clip_path("Ch2.md");
    let untagged = doc(
        "source: https://www.fanfiction.net/s/2\ntags:\n  - clippings\n",
        &words("m", 0, 30),
    );
    let e = world(&[(p.as_str(), untagged)]);
    let rec = Rec::default();
    let o = run(&e, &p, &rec);
    assert_eq!(rec.kinds(), ["file-as-kind:fanfic"]);
    assert!(var(&o, "filed").is_none());
    let tagged = doc(
        "source: https://www.fanfiction.net/s/3\ntags:\n  - clippings\n  - fanfic\n",
        &words("n", 0, 30),
    );
    let e = world(&[("Clippings/Ch3.md", tagged)]);
    let rec = Rec::default();
    run(&e, "Clippings/Ch3.md", &rec);
    assert_eq!(rec.kinds(), ["file-as-kind:fanfic"]);
}

/// WP-5b: a blog-row match writes `publication` once (never overwrites); a kinds.toml
/// hosts-only match gets none.
#[test]
fn host_row_match_sets_publication_only_when_absent() {
    let body = words("p", 0, 30);
    let clip = doc("source: https://plain.example/p/1\nauthor: Ann\n", &body);
    let e = world(&[("Clippings/A.md", clip)]);
    let rec = Rec::default();
    run(&e, "Clippings/A.md", &rec);
    assert_eq!(rec.kinds(), ["file-as-kind:blog"]);
    let t = e.read("Clippings/A.md").unwrap();
    assert!(t.contains("author: Ann\npublication: Plain Blog\n"), "{t}");
    // Existing value kept; a re-run is byte-stable.
    let have = doc(
        "source: https://plain.example/p/2\npublication: \"Mine\"\n",
        &body,
    );
    let e = world(&[("Clippings/B.md", have.clone())]);
    run(&e, "Clippings/B.md", &Rec::default());
    assert_eq!(e.read("Clippings/B.md").as_deref(), Some(have.as_str()));
    // A kinds.toml hosts-only match: no publication.
    let h = doc("source: https://www.fanfiction.net/s/9\n", &body);
    let e = world(&[("Clippings/D.md", h)]);
    run(&e, "Clippings/D.md", &Rec::default());
    assert!(!e.read("Clippings/D.md").unwrap().contains("publication"));
}

/// Round 9 Decision 2 / round 11 Decision 4: a clip filed by a serial row takes the row's
/// publication; an existing value is never overwritten.
#[test]
fn fanfic_clip_takes_the_matched_serial_publication() {
    let body = words("q", 0, 30);
    let c = doc("source: https://saga.example/ch2\nauthor: Ann\n", &body);
    let e = world(&[("Clippings/F.md", c)]);
    let rec = Rec::default();
    run(&e, "Clippings/F.md", &rec);
    assert_eq!(rec.kinds(), ["file-as-kind:fanfic"]);
    let t = e.read("Clippings/F.md").unwrap();
    assert!(t.contains("author: Ann\npublication: The Saga\n"), "{t}");
    let have = doc(
        "source: https://saga.example/ch3\npublication: \"Mine\"\n",
        &body,
    );
    let e = world(&[("Clippings/G.md", have.clone())]);
    run(&e, "Clippings/G.md", &Rec::default());
    assert_eq!(e.read("Clippings/G.md").as_deref(), Some(have.as_str()));
}

/// WP-5b acceptance: a `clippings`-tagged clip created in a day folder whose source matches a
/// fanfic serial row spawns `file-as-kind { fanfic }`, and that child files it with no move error.
#[test]
fn fanfic_clip_in_a_day_folder_files_without_a_move_error() {
    use serde_json::json;
    let p = day_clip_path("Ch9.md");
    let clip = doc(
        "source: https://saga.example/ch9\ntags:\n  - clippings\n",
        &words("f", 0, 30),
    );
    let e = world(&[(p.as_str(), clip)]);
    let rec = Rec::default();
    run(&e, &p, &rec);
    assert_eq!(rec.kinds(), ["file-as-kind:fanfic"]);
    let (open, vars) = e
        .run_action("file-as-kind", json!({"kind": "fanfic"}), active(&p))
        .expect("child files with no move error");
    assert_eq!(open.as_deref(), Some(p.as_str()));
    assert_eq!(vars["moved_path"], json!(p));
    let t = e.read(&p).unwrap();
    assert!(t.contains("fanfic"), "{t}");
    // Now filed in place: a second auto_file run is the no-op.
    let rec = Rec::default();
    let o = run(&e, &p, &rec);
    assert!(rec.kinds().is_empty());
    assert_eq!(var(&o, "filed"), Some("already"));
}

/// WP-5b: the tag starter lives on `clip-images` next to the folder starter.
#[test]
fn clip_images_has_folder_and_tag_starters() {
    use cv_actions::Starter;
    let c = example_config();
    let images = c.armed("clip-images").expect("armed");
    let sels: Vec<(Option<&str>, Option<&str>)> = images
        .starters
        .iter()
        .filter_map(|s| match s {
            Starter::Event { selector, .. } => {
                Some((selector.folder.as_deref(), selector.tag.as_deref()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(sels, [(Some("Clippings"), None), (None, Some("clippings"))]);
}

/// Plan round-12 WP-5: a blog clip filed through the spawned `file-as-kind` child gets an
/// unticked `trim-label`; an existing value is left alone.
#[test]
fn auto_filed_blog_clip_gets_an_unticked_trim_label_via_the_child() {
    use serde_json::json;
    for (fm, want) in [
        ("", "trim-label: false\n"),
        ("trim-label: true\n", "trim-label: true\n"),
    ] {
        let clip = doc(
            &format!("source: https://plain.example/p/1\n{fm}"),
            &words("p", 0, 30),
        );
        let e = world(&[("Clippings/T.md", clip)]);
        let rec = Rec::default();
        run(&e, "Clippings/T.md", &rec);
        assert_eq!(rec.kinds(), ["file-as-kind:blog"]);
        let (open, _) = e
            .run_action(
                "file-as-kind",
                json!({"kind": "blog"}),
                active("Clippings/T.md"),
            )
            .expect("child files");
        let t = e.read(&open.expect("moved path")).unwrap();
        assert!(
            t.contains(want) && t.matches("trim-label").count() == 1,
            "{t}"
        );
    }
}

/// Plan round-19-yt-cleanup-intake WP-2: a YouTube clip files as `post` under `MIN_REFINE_WORDS`
/// transcript words, else (or with no transcript section) as `transcript`; a non-video YouTube
/// URL falls through to the other rules.
#[test]
fn youtube_clip_kind_follows_transcript_length() {
    let src = "source: https://www.youtube.com/watch?v=dQw4w9WgXcQ\n";
    let cases = [
        (
            format!("## Transcript\n\n{}", words("s", 0, 120)),
            "file-as-kind:post",
        ),
        (
            format!("## Transcript\n\n{}", words("l", 0, 1500)),
            "file-as-kind:transcript",
        ),
        (words("d", 0, 30), "file-as-kind:transcript"),
    ];
    for (body, want) in cases {
        let e = world(&[("Clippings/Y.md", doc(src, &body))]);
        let rec = Rec::default();
        run(&e, "Clippings/Y.md", &rec);
        assert_eq!(rec.kinds(), vec![want.to_owned()]);
    }
    let e = world(&[(
        "Clippings/C.md",
        doc(
            "source: https://www.youtube.com/@chan\n",
            &words("c", 0, 30),
        ),
    )]);
    let rec = Rec::default();
    run(&e, "Clippings/C.md", &rec);
    assert!(rec.kinds().is_empty());
}

// ---- link-only transcript (plan intake-removals-sources-rescan WP-8, Decision 6) ---------------

const POST_URL: &str = "https://plain.example/p/ep";
const LINK_LINE: &str = "[Listen](https://api.plain.example/feed/podcast/1)";

fn post_note(body: &str) -> String {
    doc(
        &format!("title: P\nsource: {POST_URL}\ncomplete: true\nauthor:\n  - Ann\n"),
        body,
    )
}

fn clip_note(n: usize) -> String {
    doc(
        &format!("source: {POST_URL}?utm=x\nauthor:\n  - Ann\n"),
        &words("t", 0, n),
    )
}

/// A `blog` tracker row on `path` with the given evidence.
fn evidence_row(e: &StepEnv, path: &str, access: Option<&str>, complete: Option<bool>, wc: i64) {
    e.state
        .lock()
        .unwrap()
        .insert_tracker_item(&TrackerItem {
            source_kind: "blog".into(),
            source_key: "https://plain.example/feed".into(),
            item_id: POST_URL.into(),
            title: "T".into(),
            url: POST_URL.into(),
            first_seen_ms: 1,
            day: "2026-10-01".into(),
            outcome: TrackerOutcome::Note,
            score: None,
            full_body: Some(true),
            note_path: Some(path.into()),
            source_name: None,
            duration_s: None,
            word_count: Some(wc),
            access: access.map(str::to_owned),
            complete,
            full_word_count: None,
        })
        .unwrap();
}

fn tr(access: Option<&str>, complete: Option<bool>, wc: i64) -> TrackerItem {
    let e = world(&[]);
    evidence_row(&e, "Notes/Post.md", access, complete, wc);
    let rows = e
        .state
        .lock()
        .unwrap()
        .tracker_items_for_note("Notes/Post.md");
    rows.unwrap().remove(0)
}

#[test]
fn link_only_predicate_is_pure_and_strict() {
    use super::transcript_link::is_link_only;
    let ok = tr(Some("free"), Some(true), 0);
    let body = format!("\n{LINK_LINE}\n");
    assert!(is_link_only(std::slice::from_ref(&ok), &body, 300));
    // An image-wrapped link and a generated block beside it still count.
    let wrapped = "[![p](https://x.example/i.png)](https://x.example/e)";
    assert!(is_link_only(std::slice::from_ref(&ok), wrapped, 300));
    let gen_ = format!("%% cv-enrich %%\n> [!abstract]-\n> sum\n%% /cv-enrich %%\n\n{LINK_LINE}\n");
    assert!(is_link_only(std::slice::from_ref(&ok), &gen_, 300));
    // Every other shape is false.
    assert!(
        !is_link_only(std::slice::from_ref(&ok), &body, 299),
        "short clip"
    );
    assert!(!is_link_only(
        std::slice::from_ref(&ok),
        &format!("{LINK_LINE}\ntext\n"),
        300
    ));
    assert!(!is_link_only(
        std::slice::from_ref(&ok),
        &format!("{LINK_LINE} {LINK_LINE}"),
        300
    ));
    assert!(!is_link_only(
        std::slice::from_ref(&ok),
        &format!("see {LINK_LINE}"),
        300
    ));
    for bad in [
        tr(Some("paid"), Some(true), 0),
        tr(Some("unknown"), Some(true), 0),
        tr(None, Some(true), 0),
        tr(Some("free"), Some(false), 0),
        tr(Some("free"), None, 0),
        tr(Some("free"), Some(true), 12),
    ] {
        assert!(!is_link_only(&[bad], &body, 300));
    }
    assert!(!is_link_only(&[], &body, 300), "no tracker row");
}

#[test]
fn link_only_post_then_clip_links_the_pair_as_transcript() {
    let e = world(&[
        ("Notes/Post.md", post_note(LINK_LINE)),
        ("Clippings/Vid.md", clip_note(320)),
    ]);
    evidence_row(&e, "Notes/Post.md", Some("free"), Some(true), 0);
    let rec = Rec::default();
    let o = run(&e, "Clippings/Vid.md", &rec);
    assert_eq!(var(&o, "action"), Some("transcript"));
    assert_eq!(var(&o, "target"), Some("Notes/Post.md"));
    // The configured long kind (default `transcript`), whatever the host row says.
    assert_eq!(rec.kinds(), ["file-as-kind:transcript"]);
    let clip = e.read("Clippings/Vid.md").unwrap();
    assert!(clip.contains("transcript-of: \"[[Notes/Post]]\""), "{clip}");
    assert!(!clip.contains("duplicate-of"), "{clip}");
    assert!(clip.contains("\n## Transcript\n\nt0 t1"), "{clip}");
    assert_eq!(clip.matches("## Transcript").count(), 1);
    let post = e.read("Notes/Post.md").unwrap();
    assert!(
        post.contains("transcript: \"[[") && post.contains("/Vid]]\""),
        "{post}"
    );
    assert!(
        post.ends_with(&format!("{LINK_LINE}\n")),
        "body untouched: {post}"
    );
    // The clip continues through the existing pipeline: the file child enriches it.
    assert!(rec.enriched().is_empty() && var(&o, "child_job_id").is_some());
    assert!(!trashed(&e));
    // The clip's publication (set from the host row) is adopted by the post when blank.
    let p = clip.lines().find(|l| l.starts_with("publication:"));
    assert_eq!(
        post.lines().find(|l| l.starts_with("publication:")),
        p,
        "{post}"
    );
}

#[test]
fn short_complete_post_and_paywalled_excerpt_keep_the_duplicate_outcome() {
    let cases = [
        // Complete, free, short, but three lines of text: not link-only.
        (
            post_note("A short post with real text.\n\nSecond paragraph here.\n\nThird."),
            Some("free"),
        ),
        // A link-only body whose row is a paid excerpt.
        (post_note(LINK_LINE), Some("paid")),
    ];
    for (post, access) in cases {
        let e = world(&[
            ("Notes/Post.md", post),
            ("Clippings/Vid.md", clip_note(320)),
        ]);
        evidence_row(&e, "Notes/Post.md", access, Some(true), 0);
        let rec = Rec::default();
        let o = run(&e, "Clippings/Vid.md", &rec);
        assert_eq!(var(&o, "action"), Some("duplicate"), "{access:?}");
        let clip = e.read("Clippings/Vid.md").unwrap();
        assert!(clip.contains("duplicate-of: \"[[Notes/Post]]\""), "{clip}");
        assert!(!clip.contains("transcript-of") && !clip.contains("## Transcript"));
        assert!(!e.read("Notes/Post.md").unwrap().contains("transcript:"));
    }
}

#[test]
fn linking_a_clip_clears_its_whole_enrich_stamp() {
    let clip = doc(
        "source: x\nenriched: 2026-10-01\nenrich-model: fake:m1\nenrich-miss: 1\nduplicate-of: \"[[Notes/Post]]\"\n",
        "body text\n",
    );
    let pair = super::transcript_link::link_pair("Notes/Post.md");
    let t = pair.clip(&clip).unwrap().unwrap();
    assert!(t.contains("transcript-of: \"[[Notes/Post]]\""), "{t}");
    assert!(
        !t.contains("enriched:") && !t.contains("enrich-model") && !t.contains("enrich-miss"),
        "{t}"
    );
}

// ---- one publication order at every site ----------------------------------------------------

/// The record each site names for a note with `fm` frontmatter and tracker publication
/// `tracked`: `(resolver, clip filing, reconcile blank fill, backfill)`.
fn every_site(sources: &str, fm: &str, tracked: Option<&str>) -> [Option<String>; 4] {
    use super::auto_file::{clip_of, publication_for, record_kind};
    use super::reconcile_repair::decide_publication;
    let s = cv_actions::pipelines::SourcesConfig::from_table(&sources.parse().unwrap()).unwrap();
    let text = format!("---\n{fm}---\n\nBody.\n");
    let d = cv_note::FrontmatterDoc::new(text.as_str());
    let clip = clip_of(&d);
    let authors: Vec<&str> = clip.authors.iter().map(String::as_str).collect();
    [
        s.by_note(&authors, &clip.source)
            .map(|p| p.publication().to_owned()),
        record_kind(&s, &clip, |k| k == "post" || k == "fanfic")
            .map(|(_, p)| p.publication().to_owned()),
        decide_publication(&s, &[], &d, tracked).map(|(p, _)| p),
        publication_for(&s, &[], &clip, tracked),
    ]
}

fn all(name: &str) -> [Option<String>; 4] {
    std::array::from_fn(|_| Some(name.to_owned()))
}

#[test]
fn prefix_record_wins_over_an_earlier_author_record_at_every_site() {
    let s = "[[publication]]\nname = \"ByAuthor\"\nauthor = \"Ann\"\nkind = \"post\"\n[[publication]]\nname = \"ByPrefix\"\nprefix = [\"https://s.example/\"]\nkind = \"fanfic\"\n";
    let fm = "source: https://s.example/1\nauthor: Ann\n";
    assert_eq!(every_site(s, fm, None), all("ByPrefix"));
}

#[test]
fn host_only_record_fills_a_blank_publication_at_every_site() {
    let s = "[[publication]]\nname = \"HostOnly\"\nhosts = [\"h.example\"]\n";
    let fm = "source: https://h.example/p/1\n";
    assert_eq!(every_site(s, fm, None), all("HostOnly"));
}

#[test]
fn listed_host_record_wins_over_a_later_feed_on_that_host_at_every_site() {
    let s = "[[publication]]\nname = \"Listed\"\nhosts = [\"x.example\"]\n[[publication]]\nname = \"Fed\"\nfeeds = [\"https://x.example/feed\"]\n";
    let fm = "source: https://x.example/p/1\n";
    assert_eq!(every_site(s, fm, None), all("Listed"));
    assert_eq!(
        host_row("x.example", &config_sources(s), &[]).and_then(|r| r.publication),
        Some("Listed".to_owned())
    );
}

#[test]
fn alias_host_matches_the_record_host_at_every_site() {
    let s = "[[publication]]\nname = \"Tube\"\nhosts = [\"youtube.com\"]\n";
    let fm = "source: https://youtu.be/abcdefghijk\n";
    assert_eq!(every_site(s, fm, None), all("Tube"));
}

#[test]
fn resolver_beats_the_tracker_row_when_filling_a_blank_publication() {
    let s = "[[publication]]\nname = \"ByAuthor\"\nauthor = \"Ann\"\nkind = \"post\"\n";
    let fm = "source: https://none.example/1\nauthor: Ann\n";
    assert_eq!(every_site(s, fm, Some("Tracked")), all("ByAuthor"));
    // No resolver answer: the tracker row's.
    let fm = "source: https://none.example/1\n";
    let [_, _, reconcile, backfill] = every_site(s, fm, Some("Tracked"));
    assert_eq!(
        (reconcile, backfill),
        (Some("Tracked".into()), Some("Tracked".into()))
    );
}

fn config_sources(s: &str) -> cv_actions::pipelines::SourcesConfig {
    cv_actions::pipelines::SourcesConfig::from_table(&s.parse().unwrap()).unwrap()
}

/// Plan intake-stage-jobs WP-2: `auto_file`'s eligibility, read without writing. A
/// `clippings`-tagged clip in a day folder whose kind resolves has filing left (AutoFile pending,
/// where "not in the inbox" read done); once it carries the kind's tags it has none, on an
/// earlier day too; an inbox clip always has.
#[test]
fn filing_eligibility_covers_day_folder_clips() {
    use super::auto_file::filing_pending;
    let p = day_clip_path("Ch7.md");
    let clip = doc(
        "source: https://saga.example/ch7\ntags:\n  - clippings\n",
        &words("f", 0, 30),
    );
    let e = world(&[(p.as_str(), clip.clone())]);
    assert!(filing_pending(&e.config, &p, &clip));
    let filed = clip.replace("  - clippings\n", "  - clippings\n  - fanfic\n");
    assert!(!filing_pending(&e.config, &p, &filed));
    assert!(!filing_pending(
        &e.config,
        "daily/day/2020-01-01/Ch7.md",
        &filed
    ));
    assert!(filing_pending(&e.config, "Clippings/Ch7.md", &filed));
    let unmatched = doc("source: https://nowhere.example/x\n", "x");
    assert!(!filing_pending(&e.config, &p, &unmatched));
    assert_eq!(
        e.read(&p).as_deref(),
        Some(clip.as_str()),
        "nothing written"
    );
}

/// Plan tn-review-2026-11-28-remediation WP-R7 (A9): `already_filed` and `filing_pending` share
/// one `filed_as`. They differed on a kind with no `folder`: the step never read such a note as
/// filed, while the facts read a tagged one as filed. The one predicate gives the step's answer:
/// filing is pending. A placeholder folder keeps each caller's resolution (the step expands it,
/// the facts judge by tags), so a tagged note in an earlier day folder still reads filed.
#[test]
fn a_kind_without_a_folder_is_never_filed() {
    use super::auto_file::filing_pending;
    let p = "notes/Ch8.md";
    let tagged = doc(
        "source: https://saga.example/ch8\ntags:\n  - clippings\n  - fanfic\n",
        &words("g", 0, 30),
    );
    let e = world(&[(p, tagged.clone())]);
    let ex = |n: &str| -> String {
        std::fs::read_to_string(format!(
            "{}/../../config/examples/{n}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    };
    let kinds = ex("kinds.toml");
    let kinds = kinds.replacen(
        "works = true\nfolder = \"{period.day}\"\n",
        "works = true\n",
        1,
    );
    assert!(
        !kinds.contains("works = true\nfolder"),
        "fanfic's folder removed"
    );
    let (actions, captures) = (ex("actions.toml"), ex("captures.toml"));
    let folderless = config_of(&[
        ("actions.toml", &actions),
        ("kinds.toml", &kinds),
        ("captures.toml", &captures),
        ("agents.toml", &ex("agents.toml")),
        ("providers.toml", &ex("providers.toml")),
        ("sources.toml", SOURCES),
    ]);
    assert!(
        filing_pending(&folderless, p, &tagged),
        "no folder: not filed"
    );
    assert!(
        !filing_pending(&e.config, "daily/day/2020-01-01/Ch8.md", &tagged),
        "a placeholder folder is judged by tags alone"
    );
}

/// Plan intake-stage-jobs WP-4: a filed clip whose filing job failed after the move (here: tags
/// in place, lint failed) reads AutoFile failed; the retry admits `file-as-kind` again instead
/// of reporting "already filed", its move is a no-op, the rest of its steps run, and the
/// settle-site Ok clears the failure. A user-started `file-as-kind` on the filed note still runs.
#[test]
fn a_failed_filing_after_the_move_is_retried_to_the_end() {
    use crate::steps::stage_record::{Env, Happened, record};
    use cv_ingest::stage::{Stage, State};
    use serde_json::json;
    let p = day_clip_path("Ch7.md");
    let clip = doc(
        "source: https://posts.example/p/7\ntags:\n  - clippings\n  - post\n",
        &words("r", 0, 30),
    );
    let e = world(&[(p.as_str(), clip)]);
    let id = e.state.lock().unwrap().note_id_bind(&p).unwrap();
    let env = Env {
        state: &e.state,
        vault: &e.fx.vault,
        index_db: &e.fx.index_db,
        search_db: None,
        config: &e.config,
    };
    let failed = Happened::Failed("step 4 (lint): boom".into());
    record(&env, &active(&p), Stage::AutoFile, &failed).unwrap();
    let auto_file = |e: &StepEnv| {
        let reader = cv_index::Reader::open_current(&e.fx.index_db).unwrap();
        let db = e.state.lock().unwrap();
        let source = crate::note_facts::FactSource::new(reader, None);
        let fe = source.env(&e.fx.vault, &e.config, Some(&*db));
        let v = crate::note_facts::note_view(&fe, &p).unwrap().unwrap();
        v.states(crate::note_facts::attempt_cap(&e.config))
            .into_iter()
            .find(|(s, _)| *s == Stage::AutoFile)
            .unwrap()
            .1
    };
    assert_eq!(auto_file(&e), State::Failed { attempts: 1 });
    let rec = Rec::default();
    let o = run(&e, &p, &rec);
    assert_eq!(rec.kinds(), ["file-as-kind:post"], "retried, not already");
    assert!(var(&o, "filed").is_none());
    let (_, vars) = e
        .run_action("file-as-kind", json!({"kind": "post"}), active(&p))
        .expect("the retry runs to the end");
    assert_eq!(vars["moved_path"], json!(p), "the move is a no-op");
    record(
        &env,
        &active(&p),
        Stage::AutoFile,
        &Happened::Ok { skip: None },
    )
    .unwrap();
    assert!(
        e.state
            .lock()
            .unwrap()
            .stage_outcomes(id)
            .unwrap()
            .is_empty()
    );
    let rec = Rec::default();
    let o = run(&e, &p, &rec);
    assert!(rec.kinds().is_empty());
    assert_eq!(var(&o, "filed"), Some("already"));
    // User-started on the filed note: runs to the end.
    e.run_action("file-as-kind", json!({"kind": "post"}), active(&p))
        .expect("a user-started file-as-kind runs");
}
