//! Which steps and actions a replica refuses (plan multi-host-replica WP-4).

use cv_actions::StepKind;

use super::testkit::{config_of, example_config};
use super::{action_hub_only, hub_only};

/// The whole statement, so that a changed entry or a new kind is noticed.
#[test]
fn the_table_of_hub_only_steps_is_pinned() {
    use StepKind as K;
    let local = [
        K::Materialize,
        K::Capture,
        K::Guard,
        K::Move,
        K::Copy,
        K::SetProps,
        K::RemoveProps,
        K::UpsertTags,
        K::MarkForwarded,
        K::Lint,
        K::FanficTitle,
        K::SearchDelete,
        K::IntakeAdmit,
        K::IntakeFinalize,
        K::RunAction,
    ];
    let hub = [
        K::Localize,
        K::Agent,
        K::SearchUpsert,
        K::LinkScan,
        K::YtMetadata,
        K::YtChannelEnrich,
        K::XDiscover,
        K::XMetadata,
        K::XBackfill,
        K::ImageDescribe,
        K::TrackYoutube,
        K::TrackBlogs,
        K::TrackerSeed,
        K::TrackMail,
        K::AutoFile,
        K::IntakeReconcile,
        K::IgnoreVideo,
        K::DailyBrief,
        K::DupesScan,
        K::DupesResolve,
        K::CancelSourceIntake,
        K::Tidy,
        K::IntakeEnrich,
        K::TranscriptRefine,
        K::YtClipTidy,
        K::RemovalsReview,
        K::IntakeFrontmatterBackfill,
        K::MediaCleanup,
        K::IntakeConverge,
    ];
    assert_eq!(local.len() + hub.len(), StepKind::ALL.len());
    for k in local {
        assert!(!hub_only(k), "{}", k.as_str());
    }
    for k in hub {
        assert!(hub_only(k), "{}", k.as_str());
    }
}

#[test]
fn an_action_is_hub_only_through_its_run_action_chain() {
    let one = |id: &str, steps: &[&str]| {
        let mut t = format!("[[action]]\nid = \"{id}\"\n");
        for s in steps {
            let step = match *s {
                "lint" | "localize" => format!("type = \"{s}\""),
                target => format!("type = \"run_action\"\naction = \"{target}\""),
            };
            t.push_str(&format!("[[action.steps]]\n{step}\n"));
        }
        t
    };
    let actions = [
        // A cycle of local actions ends and stays local.
        one("a", &["b", "lint"]),
        one("b", &["a"]),
        // Two links down.
        one("c", &["d"]),
        one("d", &["e"]),
        one("e", &["localize"]),
        // A cycle that also reaches hub work, from either end.
        one("x", &["y"]),
        one("y", &["x", "localize"]),
    ]
    .concat();
    let config = config_of(&[("actions.toml", &actions)]);
    for (id, want) in [
        ("a", false),
        ("b", false),
        ("c", true),
        ("d", true),
        ("e", true),
        ("x", true),
        ("y", true),
    ] {
        let action = config.armed(id).unwrap();
        assert_eq!(action_hub_only(action, &config), want, "{id}");
    }
}

#[test]
fn a_replica_accepts_these_example_actions() {
    let config = example_config();
    let mut accepted: Vec<&str> = config
        .armed_actions()
        .filter(|a| !action_hub_only(a, &config))
        .map(|a| a.id.as_str())
        .collect();
    accepted.sort_unstable();
    assert_eq!(
        accepted,
        [
            "capture.daylog",
            "capture.forward-task",
            "capture.monthly-observation",
            "capture.replace-note",
            "clip-auto-file",
            "clip-images",
            "fanfic-title-backfill",
            "file-as-kind",
            "inbox-lint",
            "lint-note",
            "note.create",
            "period.fill-created",
            "period.open",
            "stage-finalize",
            "tag-note",
            "tidy",
        ]
    );
}
