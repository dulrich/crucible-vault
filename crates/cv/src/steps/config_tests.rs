//! Example-config load and step-param validation tests (was `wp10_tests.rs`). Synthetic notes in a temp
//! vault, the example config from `config/examples/`, steps driven
//! through `steps::validate`/`steps::execute` via [`super::testkit`].

use cv_actions::{ConfigSet, Step};

use super::testkit::example_config;

// ---- config ----------------------------------------------------------------------------------

#[test]
fn example_config_arms_every_action() {
    let c = example_config();
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    // Required registrations, not a global count (plan intake-stage-jobs WP-4).
    assert!(c.armed(cv_actions::MEDIA_CLEANUP_ACTION).is_some());
    for id in [
        "clip-images",
        "clip-auto-file",
        "clip-enrich",
        "intake-enrich",
        "intake-enrich-backfill",
        "period.open",
        "note.create",
        "period.fill-created",
        "capture.daylog",
        "capture.forward-task",
        "capture.replace-note",
        "capture.monthly-observation",
        "file-as-kind",
        "intake-reconcile",
        "intake-reconcile-guarded",
        "refine-transcript",
        "search-refresh",
    ] {
        assert!(c.armed(id).is_some(), "{id} armed");
    }
    let kinds = c.table("kinds.toml")["kinds"].as_table().unwrap();
    assert_eq!(kinds.len(), 9);
    assert_eq!(
        c.table("captures.toml")["capture"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
}

/// Plan job-slots-fast-lane WP-1: exactly the three short, model-free example actions are `fast`.
#[test]
fn example_config_marks_exactly_three_actions_fast() {
    let c = example_config();
    let mut fast: Vec<&str> = c
        .armed_actions()
        .filter(|a| a.fast)
        .map(|a| a.id.as_str())
        .collect();
    fast.sort_unstable();
    assert_eq!(fast, ["clip-auto-file", "file-as-kind", "link-scan"]);
}

#[test]
fn validation_rejects_bad_params() {
    let c = example_config();
    let v = |src: &str| {
        let step = Step::from_table(src.parse::<toml::Table>().unwrap()).unwrap();
        super::validate(&step, &c)
    };
    assert!(v("type = \"materialize\"\nperiod = \"year\"").is_err());
    assert!(v("type = \"materialize\"\nperiod = \"day\"").is_ok());
    let no_periods = ConfigSet::new();
    let step =
        Step::from_table("type = \"materialize\"\nperiod = \"day\"".parse().unwrap()).unwrap();
    assert!(
        super::validate(&step, &no_periods).is_err(),
        "period without settings"
    );
    assert!(v("type = \"capture\"\ntarget = \"nowhere\"").is_err());
    assert!(v("type = \"capture\"\ncapture = \"nope\"").is_err());
    assert!(v("type = \"capture\"\nmode = \"section\"").is_err());
    assert!(v("type = \"upsert_tags\"").is_err());
    assert!(v("type = \"move\"\nkind = \"nope\"").is_err());
    assert!(v("type = \"guard\"\nbogus = 1").is_err());
    assert!(v("type = \"lint\"\nsteps = { nope = true }").is_err());
    // Bare steps the runner tests use stay valid.
    assert!(v("type = \"guard\"").is_ok());
    assert!(v("type = \"set_props\"").is_ok());
}

/// Plan intake-stage-jobs WP-4: the example config arms the nine stage actions, each marked with
/// its own stage, resolving to at most one service key and ending in `intake_admit`; each holds
/// only its stage's body steps.
#[test]
fn example_config_arms_the_nine_stage_actions() {
    use cv_ingest::stage::Stage;
    let c = example_config();
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    for stage in Stage::ALL {
        let a = c
            .armed(stage.action_id())
            .unwrap_or_else(|| panic!("{} armed", stage.action_id()));
        assert_eq!(a.stage, Some(stage));
        assert!(super::action_service_key(a, &c).is_ok(), "{}", a.id);
        let (last, body) = a.steps.split_last().unwrap();
        assert_eq!(last.kind(), cv_actions::StepKind::IntakeAdmit);
        assert!(!body.is_empty());
        for s in body {
            assert_eq!(
                super::stage_record::kind_stage(s.kind()),
                Some(stage),
                "{} holds one stage",
                a.id
            );
        }
    }
    // Plan intake-stage-jobs WP-5: the convergence sweep.
    let sweep = c.armed("intake-converge").expect("intake-converge armed");
    assert_eq!(sweep.steps.len(), 1);
    assert_eq!(sweep.steps[0].kind(), cv_actions::StepKind::IntakeConverge);
    let file = c.armed("file-as-kind").unwrap();
    assert_eq!(file.stage, Some(cv_ingest::stage::Stage::AutoFile));
    assert_eq!(file.steps[0].kind(), cv_actions::StepKind::Move);
    assert_eq!(
        file.steps.last().unwrap().kind(),
        cv_actions::StepKind::IntakeAdmit
    );
}

/// Plan tn-review-2026-11-28-remediation WP-R6 (A12, audit M7): the migration-0045-shaped
/// `stage-localize` and `stage-yt-metadata` blocks, which carry neither `defer_unreachable` nor
/// `linked_channel`, load clean and keep today's behaviour: the stage bodies defer an unreachable
/// run and follow the linked channel, the same steps under an unmarked action do neither, and an
/// explicit param overrides the marker.
#[test]
fn migration_0045_shaped_stage_bodies_default_their_params_from_the_marker() {
    use std::collections::BTreeMap;

    use super::StepModule;
    let text = r#"
[[action]]
id = "stage-localize"
stage = "localize"
label = "Intake stage: localize images"
group = "Ingest"
lane = "background"
starters = []
resources = { note = true }
[[action.steps]]
type = "localize"
[[action.steps]]
type = "intake_admit"

[[action]]
id = "stage-yt-metadata"
stage = "yt_metadata"
label = "Intake stage: YouTube metadata"
group = "Ingest"
lane = "background"
starters = []
resources = { note = true }
[[action.steps]]
type = "yt_metadata"
[[action.steps]]
type = "yt_channel_enrich"   # same key; no-op unless pipelines.toml [youtube] channel_enrich = true
[[action.steps]]
type = "intake_admit"

[[action]]
id = "plain"
resources = { note = true }
[[action.steps]]
type = "localize"
[[action.steps]]
type = "yt_channel_enrich"

[[action]]
id = "plain-overridden"
resources = { note = true }
[[action.steps]]
type = "localize"
defer_unreachable = true
[[action.steps]]
type = "yt_channel_enrich"
linked_channel = true
"#;
    let files: BTreeMap<String, Option<String>> =
        BTreeMap::from([("actions.toml".to_owned(), Some(text.to_owned()))]);
    let mut c = ConfigSet::new();
    c.reload(&files, &super::validate);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    let resolved = |id: &str| {
        let a = c.armed(id).unwrap_or_else(|| panic!("{id} armed"));
        let mut defer = None;
        let mut linked = None;
        for s in &a.steps {
            match s.kind() {
                cv_actions::StepKind::Localize => {
                    let p = super::localize::Localize::parse(s.kind(), &s.params, &c).unwrap();
                    defer = Some(p.defers_unreachable(a));
                }
                cv_actions::StepKind::YtChannelEnrich => {
                    let p = super::youtube::Youtube::parse(s.kind(), &s.params, &c).unwrap();
                    linked = Some(p.follows_linked_channel(a));
                }
                _ => {}
            }
        }
        (defer, linked)
    };
    assert_eq!(resolved("stage-localize"), (Some(true), None));
    assert_eq!(resolved("stage-yt-metadata"), (None, Some(true)));
    assert_eq!(resolved("plain"), (Some(false), Some(false)));
    assert_eq!(resolved("plain-overridden"), (Some(true), Some(true)));
}
