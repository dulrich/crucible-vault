//! WP-4 `tracker_seed` tests (plan multi-host-hub): a synthetic temp vault, a temp `state.db`
//! and one local server for the feeds and the Data API (never the network, never env vars).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use cv_actions::{ConfigSet, ResourceSpec, Step};
use cv_providers::secrets::SecretSource;
use cv_state::{IntakeQuery, StateReader};
use cv_testkit::{MockHttp, Reply};
use cv_vault::test_support::LiveFixture;
use serde_json::json;

use super::*;
use crate::steps::execute;
use crate::steps::testkit::{ActionBuilder, StepEnv};
use crate::steps::web::{Overrides, test_overrides};

const CUTOFF: &str = "2026-12-10T12:00:00-06:00";
const ON: &str = "[blogs]\nenabled = true\nautomatable_window = 2\n[youtube]\nenabled = true\n[intake]\nmode = \"view\"\n";
const CAPTURES: &str = "[periods.day]\nfolder = \"daily\"\nformat = \"YYYY-MM-DD\"\n";
const KINDS: &str =
    "[kinds.blog]\nlabel = \"Blog\"\ntags = [\"blog\"]\nfolder = \"{period.day}\"\n";
const V_OLD: &str = "aaaaaaaaaa1";
const V_NEW: &str = "aaaaaaaaaa2";
const V_UNDATED: &str = "aaaaaaaaaa3";
const V_NOTED: &str = "aaaaaaaaaa4";

struct Keys(Option<&'static str>);
impl SecretSource for Keys {
    fn env_var(&self, n: &str) -> Option<String> {
        (n == "YOUTUBE_API_KEY")
            .then(|| self.0.map(str::to_owned))
            .flatten()
    }
    fn secret_file(&self, _: &str) -> Option<String> {
        None
    }
}

struct World {
    env: StepEnv,
    rt: tokio::runtime::Runtime,
    base: String,
    log: Arc<Mutex<Vec<String>>>,
    key: Option<&'static str>,
    _http: MockHttp,
}

/// One RSS item: (slug, raw pubDate, full body?).
fn rss(items: &[(&str, &str, bool)]) -> String {
    let body: String = items
        .iter()
        .map(|(s, date, full)| {
            let content = if *full {
                format!("<content:encoded><![CDATA[<p>Body of {s} here</p>]]></content:encoded>")
            } else {
                String::new()
            };
            format!("<item><title>Post {s}</title><link>https://b.example/{s}</link><pubDate>{date}</pubDate>{content}</item>")
        })
        .collect();
    format!("<rss><channel><title>B</title>{body}</channel></rss>")
}

/// Feed A. The oldest post has no body and is listed first: in listing order it would count as
/// the newest evidence and close the automatable window.
fn feed_a() -> String {
    rss(&[
        ("old0", "Tue, 01 Dec 2026 08:00:00 GMT", false),
        ("new", "Thu, 10 Dec 2026 12:00:00 -0600", true),
        ("undated", "", true),
        ("old2", "Thu, 10 Dec 2026 17:59:59 GMT", true),
        ("old1", "2026-12-09", true),
    ])
}

fn uploads() -> String {
    let item = |id: &str, at: Option<&str>| {
        let mut d = json!({"videoId": id});
        if let Some(at) = at {
            d["videoPublishedAt"] = json!(at);
        }
        json!({"snippet": {"title": format!("Feed {id}"), "publishedAt": "2026-01-01T00:00:00Z"}, "contentDetails": d})
    };
    json!({"items": [
        item(V_NOTED, Some("2026-12-11T00:00:00Z")),
        item(V_UNDATED, None),
        item(V_NEW, Some("2026-12-10T18:00:00Z")),
        item(V_OLD, Some("2026-12-10T17:59:59Z")),
    ]})
    .to_string()
}

fn videos() -> String {
    let item = |id: &str| json!({"id": id, "snippet": {"title": format!("Video {id}"), "channelId": "UCa", "channelTitle": "Chan A"}, "contentDetails": {"duration": "PT10M"}});
    json!({"items": [item(V_OLD), item(V_NEW), item(V_UNDATED)]}).to_string()
}

const CHANNEL: &str = "[[youtube]]\nchannel = \"Chan A\"\nid = \"UCa\"\n";

/// `blogs`: (name, path, extra toml).
fn world_with(pipelines: &str, blogs: &[(&str, &str, &str)], youtube: &str) -> World {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let http = MockHttp::start(move |req| {
        sink.lock().unwrap().push(req.target.clone());
        match req.target.as_str() {
            "/a" => Reply::new(200, feed_a()),
            "/broken" => Reply::new(200, "<rss><channel><item></wrong>".to_owned()),
            t if t.contains("playlistId=UUa") => Reply::new(200, uploads()),
            t if t.contains("/videos") => Reply::new(200, videos()),
            _ => Reply::new(404, Vec::new()),
        }
    });
    let base = http.url();
    let mut sources = youtube.to_owned();
    for (name, path, extra) in blogs {
        let link = if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            (*path).to_owned()
        };
        sources.push_str(&format!(
            "[[blog]]\nname = \"{name}\"\nlink = \"{link}\"\n{extra}\n"
        ));
    }
    let meta = format!("_yt_metadata/chan-a/{V_NOTED}.md");
    let fx = LiveFixture::new([(meta.as_str(), "---\nvideoId: x\n---\n")]);
    let files = BTreeMap::from([
        ("pipelines.toml".to_owned(), Some(pipelines.to_owned())),
        ("sources.toml".to_owned(), Some(sources)),
        ("captures.toml".to_owned(), Some(CAPTURES.to_owned())),
        ("kinds.toml".to_owned(), Some(KINDS.to_owned())),
        (
            "actions.toml".to_owned(),
            Some("[[action]]\nid = \"yt\"\nresources = { note = false, keys = [\"t\"] }\n[[action.steps]]\ntype = \"track_youtube\"\nlimit_per_source = 7\n".to_owned()),
        ),
    ]);
    let mut config = ConfigSet::new();
    config.reload(&files, &crate::steps::validate);
    let action = ActionBuilder::new("tracker-seed", vec![], ResourceSpec::default()).build();
    World {
        env: StepEnv::new(fx, config, action),
        rt: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
        base,
        log,
        key: Some("TESTKEY"),
        _http: http,
    }
}

fn world() -> World {
    world_with(ON, &[("A", "/a", "")], CHANNEL)
}

impl World {
    fn step(&self, kind: &str, params: serde_json::Value) -> Result<StepOutcome, StepError> {
        let _rt = self.rt.enter();
        let _o = test_overrides(Overrides {
            bases: HashMap::from([("youtube-api".to_owned(), self.base.clone())]),
            secrets: Some(Arc::new(Keys(self.key))),
        });
        let step = Step::from_table(format!("type = \"{kind}\"").parse().unwrap()).unwrap();
        let params = params.as_object().cloned().unwrap();
        let mut ctx = self.env.ctx();
        ctx.params = &params;
        execute(&step, &mut ctx)
    }

    fn seed(&self, apply: bool) -> TrackerSeedOutcome {
        let o = self
            .step("tracker_seed", json!({"before": CUTOFF, "apply": apply}))
            .unwrap();
        serde_json::from_value(Value::Object(o.vars)).unwrap()
    }

    fn ids(&self, kind: &str) -> Vec<String> {
        self.env
            .state
            .lock()
            .unwrap()
            .tracker_item_ids(kind)
            .unwrap()
    }

    /// Every row with its status, newest first.
    fn rows(&self) -> Vec<(TrackerItem, Option<char>)> {
        StateReader::open(&self.env.fx.root().join("state.db"))
            .unwrap()
            .tracker_items_with_status(&IntakeQuery::default())
            .unwrap()
    }

    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        crate::steps::util::vault_files(self.env.vault())
            .into_iter()
            .map(|p| (p.clone(), std::fs::read(self.env.vault().join(p)).unwrap()))
            .collect()
    }

    fn requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

/// (seen, old, new, undated).
fn tally(k: &TrackerSeedKind) -> (usize, usize, usize, usize) {
    (k.seen, k.old, k.new, k.undated)
}

#[test]
fn classification_table() {
    let cutoff = parse_cutoff(CUTOFF).unwrap();
    for (raw, want) in [
        // At the cutoff, in every spelling: new.
        ("Thu, 10 Dec 2026 12:00:00 -0600", "new"),
        ("Thu, 10 Dec 2026 18:00:00 GMT", "new"),
        ("2026-12-10T18:00:00Z", "new"),
        ("2026-12-10T19:00:00+01:00", "new"),
        // One second before: old.
        ("Thu, 10 Dec 2026 11:59:59 -0600", "old"),
        ("Thu, 10 Dec 2026 17:59:59 GMT", "old"),
        ("2026-12-10T17:59:59Z", "old"),
        ("2026-12-10T18:59:59+01:00", "old"),
        ("2026-12-10T18:59:59.500+0100", "old"),
        // A wrong weekday does not make the time unusable.
        ("Mon, 10 Dec 2026 17:59:59 GMT", "old"),
        // Dates compare in the cutoff's own offset.
        ("2026-12-09", "old"),
        ("2026-12-10", "undated"),
        ("2026-12-11", "new"),
        // No (known) offset: treated as the date.
        ("2026-12-09T23:59:59", "old"),
        ("2026-12-10T00:00:00", "undated"),
        ("2026-12-11 00:00:00", "new"),
        ("Thu, 10 Dec 2026 01:00:00 CEST", "undated"),
        ("Wed, 09 Dec 2026 01:00:00 CEST", "old"),
        ("", "undated"),
        ("  ", "undated"),
        ("yesterday", "undated"),
        ("2026-13-40T00:00:00Z", "undated"),
    ] {
        let got = match classify(raw, &cutoff) {
            Class::Old(_) => "old",
            Class::New => "new",
            Class::Undated => "undated",
        };
        assert_eq!(got, want, "{raw:?}");
    }
    let Class::Old(at) = classify("2026-12-09", &cutoff) else {
        panic!("old");
    };
    assert_eq!(at.to_rfc3339(), "2026-12-09T06:00:00+00:00");
}

#[test]
fn bad_job_params_fail_naming_the_value() {
    let w = world();
    for (params, want) in [
        (json!({}), "`before` is required"),
        (json!({"before": 5}), "5"),
        (json!({"before": "2026-12-10"}), "\"2026-12-10\""),
        (
            json!({"before": "2026-12-10T12:00:00"}),
            "\"2026-12-10T12:00:00\"",
        ),
        (json!({"before": format!(" {CUTOFF}")}), "\" 2026-12-10T"),
        (json!({"before": CUTOFF, "apply": "yes"}), "\"yes\""),
    ] {
        match w.step("tracker_seed", params) {
            Err(StepError::Failed { message, .. }) => {
                assert!(message.contains(want), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(w.requests().is_empty());
}

#[test]
fn preview_counts_every_class_and_writes_only_the_report() {
    let w = world();
    let before = w.files();
    let o = w.seed(false);
    assert!(!o.apply && o.failed_sources.is_empty());
    assert_eq!(
        o.kinds.iter().map(|k| k.kind.as_str()).collect::<Vec<_>>(),
        ["youtube", "blog"]
    );
    assert_eq!(tally(&o.kinds[0]), (1, 1, 1, 1), "the noted video is seen");
    assert_eq!(tally(&o.kinds[1]), (0, 3, 1, 1));
    assert!(w.rows().is_empty());
    for kind in [youtube::KIND, blogs::KIND] {
        assert!(
            w.env
                .state
                .lock()
                .unwrap()
                .ignored_ids(kind)
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(w.files(), before);
    // The tracker's own window, and no per-video call.
    let requests = w.requests();
    assert!(
        requests.iter().any(|r| r.contains("maxResults=7")),
        "{requests:?}"
    );
    assert!(!requests.iter().any(|r| r.contains("/videos")));

    let report = Path::new(&o.report);
    assert_eq!(
        report.parent().unwrap(),
        std::fs::canonicalize(w.env.fx.root())
            .unwrap()
            .join("tracker-seed")
    );
    assert!(o.report.ends_with("Z-preview.tsv"));
    let text = std::fs::read_to_string(report).unwrap();
    let rows: Vec<Vec<&str>> = text.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(
        rows[0],
        [
            "kind",
            "class",
            "source",
            "item_id",
            "published",
            "title",
            "url"
        ]
    );
    let order: Vec<(&str, &str)> = rows[1..].iter().map(|r| (r[0], r[1])).collect();
    assert_eq!(
        order,
        [
            ("youtube", "undated"),
            ("blog", "undated"),
            ("youtube", "new"),
            ("blog", "new")
        ]
    );
    assert_eq!(
        rows[4],
        [
            "blog",
            "new",
            "A",
            "https://b.example/new",
            "Thu, 10 Dec 2026 12:00:00 -0600",
            "Post new",
            "https://b.example/new"
        ]
    );
    assert_ne!(w.seed(false).report, o.report, "a new file per run");
    assert_eq!(field(" a\tb\r\nc "), "a b  c");
}

#[test]
fn apply_seeds_once_and_the_trackers_surface_exactly_the_rest() {
    let w = world();
    let o = w.seed(true);
    assert!(o.report.ends_with("Z-apply.tsv"));
    assert_eq!(tally(&o.kinds[0]), (1, 1, 1, 1));
    assert_eq!(tally(&o.kinds[1]), (0, 3, 1, 1));
    // The first-run seed is persisted beside the cutoff row.
    assert_eq!(w.ids(youtube::KIND), [V_OLD, V_NOTED]);

    let rows = w.rows();
    let seeded: Vec<_> = rows
        .iter()
        .filter(|(r, _)| r.source_key != "seed")
        .collect();
    assert_eq!(seeded.len(), 4);
    for (r, status) in &seeded {
        assert_eq!((r.outcome, *status), (TrackerOutcome::Skipped, Some('-')));
        assert!(!r.title.is_empty() && !r.url.is_empty());
    }
    {
        let st = w.env.state.lock().unwrap();
        assert!(st.tracker_open_rows(blogs::KIND).unwrap().is_empty());
        let open = st.tracker_open_rows(youtube::KIND).unwrap();
        assert!(open.iter().all(|r| r.source_key == "seed"), "{open:?}");
        // Newest post first, whatever the feed's order, with the evidence.
        let key = format!("{}/a", w.base);
        let blog = st.tracker_items_for_source(blogs::KIND, &key, 10).unwrap();
        let got: Vec<_> = blog
            .iter()
            .map(|r| (r.item_id.rsplit('/').next().unwrap(), r.full_body))
            .collect();
        assert_eq!(
            got,
            [
                ("old2", Some(true)),
                ("old1", Some(true)),
                ("old0", Some(false))
            ]
        );
        assert!(
            blog.windows(2)
                .all(|p| p[0].first_seen_ms > p[1].first_seen_ms)
        );
    }
    assert_eq!(intake_view_rows(&w), 0, "seeded rows are in no Intake view");

    let again = w.seed(false);
    assert_eq!(tally(&again.kinds[0]), (2, 0, 1, 1));
    assert_eq!(tally(&again.kinds[1]), (3, 0, 1, 1));
    w.seed(true);
    assert_eq!(w.rows(), rows, "a second apply changes nothing");

    // The trackers then surface the new and undated items, and nothing else.
    let o = w.step("track_youtube", json!({})).unwrap();
    assert_eq!((&o.vars["new"], &o.vars["lines"]), (&json!(2), &json!(2)));
    let o = w.step("track_blogs", json!({})).unwrap();
    assert_eq!((&o.vars["new"], &o.vars["notes"]), (&json!(2), &json!(2)));
    let mut surfaced: Vec<String> = w
        .rows()
        .into_iter()
        .filter(|(r, _)| r.outcome != TrackerOutcome::Skipped)
        .map(|(r, _)| r.item_id)
        .collect();
    surfaced.sort();
    assert_eq!(
        surfaced,
        [
            V_NEW,
            V_UNDATED,
            "https://b.example/new",
            "https://b.example/undated"
        ]
    );
    assert!(intake_view_rows(&w) > 0, "the views do show surfaced items");
}

/// The rows every shipped `tracker_items` view shows for today's note: the definitions of
/// `config/examples/views` and the Intake views of `crates/views/defs`.
fn intake_view_rows(w: &World) -> usize {
    let config = tempfile::tempdir().unwrap();
    let dir = config.path().join("views");
    std::fs::create_dir(&dir).unwrap();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for from in ["config/examples/views", "crates/views/defs"] {
        for e in std::fs::read_dir(repo.join(from)).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "toml") {
                std::fs::copy(&p, dir.join(p.file_name().unwrap())).unwrap();
            }
        }
    }
    let mut host = views::ViewHost::new(config.path(), &w.env.fx.index_db)
        .with_state_db(&w.env.fx.root().join("state.db"));
    let ids = host.view_ids_for(views::def::Source::TrackerItems);
    assert!(ids.len() >= 2, "{ids:?}");
    let generation = cv_index::Reader::open_current(&w.env.fx.index_db)
        .unwrap()
        .generation();
    let today = format!("daily/{}.md", local_day());
    ids.iter()
        .map(|id| {
            let req = views::RunRequest {
                this_path: Some(&today),
                ..views::RunRequest::view(id)
            };
            host.run(generation, &req).unwrap().rows().count()
        })
        .sum()
}

#[test]
fn a_missing_key_fails_each_channel_without_a_request_and_still_persists_the_first_run_seed() {
    let mut w = world_with(ON, &[], CHANNEL);
    w.key = None;
    let o = w.seed(true);
    assert_eq!((o.kinds[0].sources, o.kinds[0].failed), (1, 1));
    assert_eq!(tally(&o.kinds[0]), (0, 0, 0, 0));
    assert_eq!(o.failed_sources.len(), 1);
    assert_eq!(o.failed_sources[0].name, "Chan A");
    assert!(o.failed_sources[0].reason.contains("key missing"));
    assert!(w.requests().is_empty());
    assert_eq!(w.ids(youtube::KIND), [V_NOTED]);
}

#[test]
fn failed_excluded_invalid_and_disabled_sources_are_told_apart() {
    let w = world_with(
        &ON.replace("[youtube]\nenabled = true", "[youtube]\nenabled = false"),
        &[
            ("Gone", "/gone", ""),
            ("Broken", "/broken", ""),
            ("A", "/a", ""),
            ("Skip", "/skipped", "priority = \"skip\""),
            ("Bad", "ftp://nope", ""),
        ],
        CHANNEL,
    );
    let o = w.seed(true);
    assert!(o.kinds[0].disabled);
    assert!(
        w.ids(youtube::KIND).is_empty(),
        "a disabled kind writes nothing"
    );
    let k = &o.kinds[1];
    assert_eq!((k.sources, k.failed, k.excluded, k.invalid), (3, 2, 1, 1));
    assert_eq!(tally(k), (0, 3, 1, 1), "the good feed is seeded");
    let failed: Vec<(&str, &str)> = o
        .failed_sources
        .iter()
        .map(|f| (f.name.as_str(), f.reason.as_str()))
        .collect();
    assert_eq!(
        failed,
        [
            ("Gone", "blog-feed: not found (HTTP 404)"),
            ("Broken", "the feed could not be parsed")
        ]
    );
    let good = format!("{}/a", w.base);
    assert!(w.rows().iter().all(|(r, _)| r.source_key == good));
    let requests = w.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(!requests.iter().any(|r| r == "/skipped"));
}
