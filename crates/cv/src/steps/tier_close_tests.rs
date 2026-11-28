//! Publication-tier closure tests (plan intake-stage-jobs WP-6): the example config plus a
//! synthetic `sources.toml` over a temp vault + index and a temp `state.db`; tracker rows are
//! inserted directly and the close phase / admission run against them.

use std::sync::Mutex;

use cv_actions::{ConfigSet, Step};
use cv_ingest::stage::{NOT_PURCHASED, Stage, State};
use cv_protocol::TrackerOutcome;
use cv_state::TrackerItem;
use cv_vault::test_support::LiveFixture;
use serde_json::{Map, Value};

use super::testkit::{StepEnv, active, config_of};
use super::tier_close::{Counts, close_phase};
use super::{Admission, StageAdmitter, execute};

const FEED: &str = "https://p.example/feed";
const NOTE: &str = "Letters/Post.md";

#[derive(Default)]
struct Rec(Mutex<Vec<String>>);

impl StageAdmitter for Rec {
    fn admit_stage(&self, id: &str, _: &str, _: Map<String, Value>) -> Result<Admission, String> {
        let mut v = self.0.lock().unwrap();
        v.push(id.to_owned());
        Ok(Admission::Inserted(format!("job-{}", v.len())))
    }
}

fn config(tier: Option<&str>) -> ConfigSet {
    let ex = |n: &str| -> String {
        std::fs::read_to_string(format!(
            "{}/../../config/examples/{n}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    };
    let tier = tier
        .map(|t| format!("tier = \"{t}\"\n"))
        .unwrap_or_default();
    let sources = format!(
        "[[publication]]\nname = \"P\"\nfeeds = [\"{FEED}\"]\nfrom = [\"@p.example\"]\n{tier}"
    );
    let mut files: Vec<(&str, String)> = [
        "actions.toml",
        "kinds.toml",
        "captures.toml",
        "agents.toml",
        "providers.toml",
    ]
    .into_iter()
    .map(|n| (n, ex(n)))
    .collect();
    files.push(("sources.toml", sources));
    let refs: Vec<(&str, &str)> = files.iter().map(|(n, s)| (*n, s.as_str())).collect();
    config_of(&refs)
}

fn body(words: &str) -> String {
    format!(
        "---\npost-id: https://p.example/p/post\nsource: https://p.example/p/post\n---\n{words}\n"
    )
}

fn env(tier: Option<&str>) -> StepEnv {
    let config = config(tier);
    let action = config.armed("stage-file").unwrap().clone();
    let env = StepEnv::new(
        LiveFixture::new([(NOTE, body("A paid stub."))]),
        config,
        action,
    );
    env.state.lock().unwrap().note_id_bind(NOTE).unwrap();
    env
}

fn row(kind: &str, key: &str, item: &str, access: Option<&str>) -> TrackerItem {
    TrackerItem {
        source_kind: kind.into(),
        source_key: key.into(),
        item_id: item.into(),
        title: "Post".into(),
        url: "https://p.example/p/post".into(),
        first_seen_ms: 1,
        day: "2026-11-01".into(),
        outcome: TrackerOutcome::Note,
        score: None,
        full_body: Some(true),
        note_path: Some(NOTE.into()),
        source_name: Some("P".into()),
        duration_s: None,
        word_count: Some(3),
        access: access.map(str::to_owned),
        complete: Some(false),
        full_word_count: None,
    }
}

fn insert(env: &StepEnv, r: &TrackerItem) {
    assert!(env.state.lock().unwrap().insert_tracker_item(r).unwrap());
}

fn status(env: &StepEnv, r: &TrackerItem) -> Option<char> {
    env.state
        .lock()
        .unwrap()
        .tracker_item_status(&r.source_kind, &r.source_key, &r.item_id)
        .unwrap()
        .unwrap()
}

fn phase(env: &StepEnv, dry: bool) -> Counts {
    let mut c = Counts::default();
    close_phase(&env.ctx(), dry, &mut c).unwrap();
    c
}

fn states(env: &StepEnv) -> Vec<(Stage, State)> {
    let reader = cv_index::Reader::open_current(&env.fx.index_db).unwrap();
    let db = env.state.lock().unwrap();
    let fe = crate::note_facts::FactEnv {
        vault: &env.fx.vault,
        config: &env.config,
        reader: &reader,
        state: Some(&*db),
        indexed: None,
    };
    crate::note_facts::note_view(&fe, NOTE)
        .unwrap()
        .unwrap()
        .states(crate::note_facts::attempt_cap(&env.config))
}

/// Every stage is settled and the model stage (enrich) reads skipped "not purchased" (a done or
/// fact-skipped stage keeps its own state).
fn closed(env: &StepEnv) -> bool {
    let st = states(env);
    st.iter().all(|(_, s)| s.is_settled())
        && st.iter().any(|(g, s)| {
            *g == Stage::Enrich && matches!(s, State::Skipped { reason: r } if r == NOT_PURCHASED)
        })
}

fn any_not_purchased(env: &StepEnv) -> bool {
    states(env)
        .iter()
        .any(|(_, s)| matches!(s, State::Skipped { reason: r } if r == NOT_PURCHASED))
}

fn admitted(env: &StepEnv) -> Vec<String> {
    let rec = Rec::default();
    let step = Step::from_table("type = \"intake_admit\"".parse().unwrap()).unwrap();
    let context = active(NOTE);
    let mut ctx = env.ctx();
    ctx.context = &context;
    ctx.admitter = &rec;
    execute(&step, &mut ctx).unwrap();
    rec.0.into_inner().unwrap()
}

#[test]
fn close_phase_closes_known_open_rows_above_the_tier_and_dry_writes_nothing() {
    let env = env(None);
    let blog = row("blog", FEED, "https://p.example/p/post", Some("paid"));
    insert(&env, &blog);
    assert!(!admitted(&env).is_empty(), "open before the phase");
    let dry = phase(&env, true);
    assert_eq!((dry.tier_closed_rows, dry.tier_closed_notes), (1, 1));
    assert_eq!(status(&env, &blog), None, "dry closes nothing");
    assert!(!any_not_purchased(&env));
    let c = phase(&env, false);
    assert_eq!(
        (c.tier_closed_rows, c.tier_closed_notes, c.tier_kept_open),
        (1, 1, 0)
    );
    assert_eq!(status(&env, &blog), Some('x'));
    assert!(closed(&env), "{:?}", states(&env));
    assert!(admitted(&env).is_empty(), "a closed note admits nothing");
    // A second run finds nothing open.
    let again = phase(&env, false);
    assert_eq!((again.tier_closed_rows, again.tier_closed_notes), (0, 0));
}

#[test]
fn a_covering_tier_and_unknown_access_keep_rows_open() {
    let env = env(Some("paid"));
    let blog = row("blog", FEED, "https://p.example/p/post", Some("paid"));
    insert(&env, &blog);
    let unknown = row("blog", FEED, "https://p.example/p/other", Some("unknown"));
    insert(&env, &unknown);
    let c = phase(&env, false);
    assert_eq!((c.tier_closed_rows, c.tier_closed_notes), (0, 0));
    assert_eq!((status(&env, &blog), status(&env, &unknown)), (None, None));
    assert!(!any_not_purchased(&env));
}

#[test]
fn one_in_tier_row_keeps_the_note_open() {
    let env = env(None);
    let blog = row("blog", FEED, "https://p.example/p/post", Some("paid"));
    insert(&env, &blog);
    let mail = row("mail", "P", "m1@p.example", Some("free"));
    insert(&env, &mail);
    let c = phase(&env, false);
    assert_eq!(
        (c.tier_closed_rows, c.tier_closed_notes, c.tier_kept_open),
        (0, 0, 1)
    );
    assert_eq!((status(&env, &blog), status(&env, &mail)), (None, None));
    assert!(!any_not_purchased(&env));
    assert!(!admitted(&env).is_empty());
}

#[test]
fn a_later_tier_raise_reopens_nothing() {
    let mut env = env(None);
    let blog = row("blog", FEED, "https://p.example/p/post", Some("paid"));
    insert(&env, &blog);
    phase(&env, false);
    assert!(closed(&env));
    env.config = config(Some("founding"));
    let c = phase(&env, false);
    assert_eq!((c.tier_closed_rows, c.tier_closed_notes), (0, 0));
    assert_eq!(status(&env, &blog), Some('x'));
    assert!(closed(&env), "still not purchased after the raise");
    assert!(admitted(&env).is_empty());
}

#[test]
fn a_not_purchased_closure_and_a_plain_tick_are_distinguishable() {
    // A plain tick (user or completeness) of an above-tier row: never read as a closure.
    let env1 = env(None);
    let ticked = row("blog", FEED, "https://p.example/p/post", Some("paid"));
    insert(&env1, &ticked);
    env1.state
        .lock()
        .unwrap()
        .set_tracker_item_status("blog", FEED, &ticked.item_id, Some('x'))
        .unwrap();
    let c = phase(&env1, false);
    assert_eq!((c.tier_closed_rows, c.tier_closed_notes), (0, 0));
    assert!(!any_not_purchased(&env1), "a plain tick is not a closure");
    // A closure is not a plain tick: its stages read skipped "not purchased".
    let env2 = env(None);
    let closing = row("blog", FEED, "https://p.example/p/post", Some("paid"));
    insert(&env2, &closing);
    phase(&env2, false);
    assert_eq!(status(&env2, &closing), Some('x'));
    assert!(closed(&env2));
}

#[test]
fn a_closed_note_whose_content_changes_still_reads_skipped() {
    let env = env(None);
    let blog = row("blog", FEED, "https://p.example/p/post", Some("paid"));
    insert(&env, &blog);
    phase(&env, false);
    assert!(closed(&env));
    env.fx.write(
        NOTE,
        body("A different body with ![x](https://img.example/a.png)"),
    );
    assert!(closed(&env), "{:?}", states(&env));
    assert!(admitted(&env).is_empty());
}
