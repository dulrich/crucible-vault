use super::*;

fn ok(_: &Step, _: &ConfigSet) -> Result<(), String> {
    Ok(())
}

fn files(actions: &str) -> BTreeMap<String, Option<String>> {
    BTreeMap::from([("actions.toml".to_owned(), Some(actions.to_owned()))])
}

const GOOD: &str = r#"
[[action]]
id = "a"
label = "A"
durable = false
[[action.params]]
name = "title"
label = "Title"
kind = "text"
required = true
[[action.steps]]
type = "set_props"

[[action]]
id = "b"
[[action.steps]]
type = "guard"
"#;

/// Plan round-20-transcript-heading-auto-holds WP-2: `hold` parses; a non-bool is an error.
#[test]
fn hold_key_parses_and_rejects_non_bool() {
    let mut c = ConfigSet::new();
    c.reload(
        &files("[[action]]\nid = \"h\"\nhold = true\n[[action.steps]]\ntype = \"guard\"\n"),
        &ok,
    );
    assert!(c.armed("h").unwrap().hold);
    c.reload(
        &files("[[action]]\nid = \"h\"\nhold = \"yes\"\n[[action.steps]]\ntype = \"guard\"\n"),
        &ok,
    );
    assert_eq!(c.errors().len(), 1, "{:?}", c.errors());
}

/// Plan tn-review-2026-11-04-remediation Decision 6: `hold = true` with `resources.note =
/// false` is a load error (the opt-in would silently do nothing).
#[test]
fn hold_without_resources_note_is_rejected() {
    let mut c = ConfigSet::new();
    c.reload(
        &files(
            "[[action]]\nid = \"h\"\nhold = true\nresources = { note = false, keys = [\"k::x\"] }\n[[action.steps]]\ntype = \"guard\"\n",
        ),
        &ok,
    );
    assert!(c.armed("h").is_none());
    assert_eq!(c.errors().len(), 1, "{:?}", c.errors());
    assert!(
        c.errors()[0].contains("hold = true needs resources.note"),
        "{:?}",
        c.errors()
    );
}

/// Plan job-slots-fast-lane WP-1: `fast` parses (default false), a non-bool is an error.
#[test]
fn fast_key_parses_and_rejects_non_bool() {
    let mut c = ConfigSet::new();
    c.reload(
        &files("[[action]]\nid = \"f\"\nfast = true\n[[action.steps]]\ntype = \"guard\"\n"),
        &ok,
    );
    assert!(c.armed("f").unwrap().fast);
    c.reload(
        &files("[[action]]\nid = \"f\"\n[[action.steps]]\ntype = \"guard\"\n"),
        &ok,
    );
    assert!(!c.armed("f").unwrap().fast);
    c.reload(
        &files("[[action]]\nid = \"f\"\nfast = \"yes\"\n[[action.steps]]\ntype = \"guard\"\n"),
        &ok,
    );
    assert_eq!(c.errors().len(), 1, "{:?}", c.errors());
}

/// Plan job-slots-fast-lane WP-1 (audit E2): `fast` rejects inline model-calling steps and
/// accepts a `run_action` child enqueue.
#[test]
fn fast_rejects_model_calling_steps_but_accepts_run_action() {
    for kind in [
        "agent",
        "intake_enrich",
        "transcript_refine",
        "image_describe",
    ] {
        let mut c = ConfigSet::new();
        let src = format!(
            "[[action]]\nid = \"f\"\nfast = true\n[[action.steps]]\ntype = \"guard\"\n[[action.steps]]\ntype = \"{kind}\"\n"
        );
        c.reload(&files(&src), &ok);
        assert!(c.armed("f").is_none(), "{kind} armed");
        assert_eq!(c.errors().len(), 1, "{kind}: {:?}", c.errors());
        assert!(c.errors()[0].contains(kind), "{:?}", c.errors());
    }
    let mut c = ConfigSet::new();
    c.reload(
        &files("[[action]]\nid = \"f\"\nfast = true\n[[action.steps]]\ntype = \"run_action\"\naction = \"x\"\n"),
        &ok,
    );
    assert!(c.armed("f").unwrap().fast, "{:?}", c.errors());
}

#[test]
fn good_then_bad_keeps_old_actions_and_reports() {
    let mut c = ConfigSet::new();
    c.reload(&files(GOOD), &ok);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    assert_eq!(
        c.armed_actions().count(),
        3,
        "2 + the built-in media cleanup"
    );
    let a = c.armed("a").unwrap();
    assert_eq!(a.params[0].kind, ParamKind::Text);
    assert!(!a.durable);
    assert!(!a.hold);
    assert_eq!(a.starters, vec![Starter::Command]);
    c.reload(&files("[[action]\nid = "), &ok);
    let errs = c.errors();
    assert_eq!(errs.len(), 1);
    assert!(errs[0].starts_with("actions.toml:"), "{errs:?}");
    assert_eq!(
        c.armed_actions().count(),
        3,
        "last valid version kept (+ built-in)"
    );
    // A parseable file with one invalid entry disarms exactly that action.
    c.reload(
        &files(&format!("{GOOD}\n[[action]]\nid = \"c\"\nbogus = 1\n")),
        &ok,
    );
    assert!(c.armed("c").is_none());
    assert!(c.is_known("c"));
    assert!(c.disarm_reason("c").unwrap().contains("bogus"));
    assert!(c.armed("a").is_some());
    // Missing file → empty.
    c.reload(&BTreeMap::new(), &ok);
    assert_eq!(c.armed_actions().count(), 1, "only the built-in");
    assert!(c.errors().is_empty());
}

#[test]
fn empty_selector_and_bad_steps_disarm() {
    let src = r#"
[[action]]
id = "storm"
[[action.steps]]
type = "lint"
[[action.starters]]
type = "event"
kinds = ["created"]
[action.starters.selector]

[[action]]
id = "fine"
[[action.steps]]
type = "lint"
[[action.starters]]
type = "event"
kinds = ["modified"]
origin = "any"
selector = { folder = "inbox" }

[[action]]
id = "badstep"
[[action.steps]]
type = "agent"
"#;
    let mut c = ConfigSet::new();
    let v = |s: &Step, _: &ConfigSet| {
        if s.kind() == crate::StepKind::Agent {
            Err("no agents configured".to_owned())
        } else {
            Ok(())
        }
    };
    c.reload(&files(src), &v);
    assert!(c.disarm_reason("storm").unwrap().contains("empty selector"));
    assert!(c.disarm_reason("badstep").unwrap().contains("no agents"));
    assert!(c.armed("fine").is_some());
    assert_eq!(c.errors().len(), 2);
}

#[test]
fn needs_parse_typed_and_unknown_need_disarms() {
    let src = r#"
[[action]]
id = "typed"
needs = ["active_path", "line"]
[[action.steps]]
type = "lint"

[[action]]
id = "bogus"
needs = ["active_path", "cursor"]
[[action.steps]]
type = "lint"
"#;
    let mut c = ConfigSet::new();
    c.reload(&files(src), &ok);
    assert_eq!(
        c.armed("typed").unwrap().needs,
        vec![ContextNeed::ActivePath, ContextNeed::Line]
    );
    assert!(c.armed("bogus").is_none());
    assert_eq!(c.disarm_reason("bogus"), Some("unknown need \"cursor\""));
}

#[test]
fn schedules_attach_and_raw_tables_load() {
    let mut f = files(GOOD);
    f.insert(
        "schedules.toml".into(),
        Some("[[schedule]]\naction = \"b\"\nevery = \"30m\"\n[[schedule]]\naction = \"zz\"\nevery = \"1h\"\n".into()),
    );
    f.insert("kinds.toml".into(), Some("[book]\nfolder = \"x\"\n".into()));
    let mut c = ConfigSet::new();
    c.reload(&f, &ok);
    assert!(
        c.armed("b")
            .unwrap()
            .starters
            .contains(&Starter::Schedule(Schedule::Every {
                period_ms: 1_800_000
            }))
    );
    assert_eq!(c.errors().len(), 1, "unknown action reported");
    assert!(c.table("kinds.toml").contains_key("book"));
    assert!(c.table("agents.toml").is_empty());
}

#[test]
fn typed_pipeline_files_hot_reload_and_keep_last_valid() {
    let mut c = ConfigSet::new();
    assert!(!c.pipelines().youtube.enabled, "absent = off");
    let mut f = BTreeMap::new();
    f.insert(
        "pipelines.toml".to_owned(),
        Some("[youtube]\nenabled = true\n".to_owned()),
    );
    f.insert(
        "sources.toml".to_owned(),
        Some("[[youtube]]\nchannel = \"C\"\nid = \"UC1\"\n".to_owned()),
    );
    c.reload(&f, &ok);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    assert!(c.pipelines().youtube.enabled);
    assert_eq!(c.sources().youtube.len(), 1);
    // Type error: last valid kept, reported.
    f.insert(
        "pipelines.toml".to_owned(),
        Some("[youtube]\nenabled = \"yes\"\n".to_owned()),
    );
    c.reload(&f, &ok);
    assert!(c.pipelines().youtube.enabled);
    assert!(c.errors().iter().any(|e| e.starts_with("pipelines.toml:")));
    // Removed files: everything off, errors cleared.
    c.reload(&BTreeMap::new(), &ok);
    assert!(!c.pipelines().youtube.enabled);
    assert!(c.sources().youtube.is_empty());
    assert!(c.errors().is_empty());
}

/// Plan tidiness-trash-orphans WP-1: `vault.toml` absent = defaults; invalid keeps the
/// last valid value and reports.
#[test]
fn vault_toml_absent_valid_invalid() {
    use crate::vault::TrashLocation;
    let mut c = ConfigSet::new();
    assert_eq!(c.vault().trash.location, TrashLocation::Vault);
    let mut f = BTreeMap::new();
    f.insert(
        "vault.toml".to_owned(),
        Some("[trash]\nlocation = \"system\"\nretention_days = 7\n".to_owned()),
    );
    c.reload(&f, &ok);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    assert_eq!(c.vault().trash.location, TrashLocation::System);
    f.insert(
        "vault.toml".to_owned(),
        Some("[trash]\nlocation = \"bin\"\n".to_owned()),
    );
    c.reload(&f, &ok);
    assert_eq!(c.vault().trash.location, TrashLocation::System);
    assert_eq!(c.vault().trash.retention_days, 7);
    assert!(c.errors().iter().any(|e| e.starts_with("vault.toml:")));
    c.reload(&BTreeMap::new(), &ok);
    assert_eq!(c.vault().trash.location, TrashLocation::Vault);
    assert!(c.errors().is_empty());
}

/// Plan public-release WP-2 (C#7, C#9, C#1): empty config = the neutral defaults; the shared
/// exclude list derives from the app folder and the configured metadata roots; an explicit
/// list (the owner's five folders) is used as stated.
#[test]
fn structure_defaults_and_shared_exclude_list() {
    let mut c = ConfigSet::new();
    c.reload(&BTreeMap::new(), &ok);
    assert_eq!(c.app_folder(), "_crucible");
    assert_eq!(
        c.vault().structure.raw_transcript_folder(),
        "_raw_transcript"
    );
    assert_eq!(c.day_folder(), "daily/day");
    assert_eq!(
        c.exclude_folders(),
        [
            ".trash",
            "_custom",
            "_crucible",
            "_yt_metadata",
            "_x_metadata"
        ]
    );
    let f = |pairs: &[(&str, &str)]| -> BTreeMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), Some((*v).to_owned())))
            .collect()
    };
    c.reload(
        &f(&[
            ("vault.toml", "[structure]\napp_folder = \"/_app/\"\n"),
            ("pipelines.toml", "[youtube]\nmetadata_root = \"_yt\"\n"),
            ("captures.toml", "[periods.day]\nfolder = \"journal/\"\n"),
        ]),
        &ok,
    );
    assert_eq!(c.app_folder(), "_app");
    assert_eq!(c.day_folder(), "journal");
    assert_eq!(
        c.exclude_folders(),
        [".trash", "_custom", "_app", "_yt", "_x_metadata"]
    );
    c.reload(
        &f(&[(
            "vault.toml",
            "[structure]\nexclude = [\".trash\", \"initiatives\", \"_yt_metadata\", \"_custom\", \"_crucible\", \"initiatives/\"]\n",
        )]),
        &ok,
    );
    assert_eq!(
        c.exclude_folders(),
        [
            ".trash",
            "initiatives",
            "_yt_metadata",
            "_custom",
            "_crucible"
        ]
    );
    assert!(c.errors().is_empty(), "{:?}", c.errors());
}

/// Plan sources-publication-model WP-2: a fold that merged legacy rows reaches the config's
/// load-notice surface, never its errors.
#[test]
fn sources_fold_notice_is_a_load_notice() {
    let mut c = ConfigSet::default();
    let mut f = BTreeMap::new();
    f.insert(
        "sources.toml".to_owned(),
        Some(
            "[[blog]]\nname = \"P\"\nlink = \"https://p.example/feed\"\n\
             [[newsletter]]\nname = \"P\"\nfrom = [\"a@p.example\"]\n"
                .to_owned(),
        ),
    );
    c.reload(&f, &ok);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    let n = c.notices();
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(n[0].contains("\"P\" (blog+newsletter)"), "{n:?}");
    c.reload(&BTreeMap::new(), &ok);
    assert!(c.notices().is_empty());
}

/// Plan sources-publication-model WP-5: the record's `works` wins, else its kind's, else false.
#[test]
fn in_works_resolves_record_then_kind_then_false() {
    let kinds: toml::Table =
        "[kinds.on]\nworks = true\n[kinds.off]\nlabel = 'x'\n[kinds.bad]\nworks = 'yes'\n"
            .parse()
            .unwrap();
    let p = |kind: Option<&str>, works: Option<bool>| Publication {
        kind: kind.map(str::to_owned),
        works,
        ..Publication::default()
    };
    let r = |k, w| resolve_in_works(&kinds, &p(k, w)).unwrap();
    assert!(r(Some("on"), None));
    assert!(!r(Some("on"), Some(false)));
    assert!(r(Some("off"), Some(true)));
    assert!(!r(Some("off"), None));
    assert!(!r(Some("undefined"), None));
    assert!(!r(None, None));
    assert!(r(None, Some(true)));
    // A malformed kind `works` is an error when consulted, never false; the record wins first.
    assert!(resolve_in_works(&kinds, &p(Some("bad"), None)).is_err());
    assert!(r(Some("bad"), Some(true)));
}

/// The In-Works rule over raw values: own setting, else the kind's default, else off.
#[test]
fn works_rule_truth_table() {
    for own in [None, Some(true), Some(false)] {
        for kind in [None, Some("k")] {
            for default in [None, Some(true), Some(false)] {
                let got = works_rule(own, kind, |_| default, false);
                let want = own.or(kind.and(default)).unwrap_or(false);
                assert_eq!(got, want, "own {own:?} kind {kind:?} default {default:?}");
            }
        }
    }
    // The kind default is looked up only when the record has no own setting and has a kind.
    let never = |_: &str| -> Option<bool> { panic!("looked up") };
    assert!(works_rule(Some(true), Some("k"), never, false));
    assert!(!works_rule(None, None, never, false));
}

/// Plan intake-removals-sources-rescan WP-4: the built-in media cleanup action is always armed
/// (no user config needed); a user action under its reserved id is refused and the built-in wins.
#[test]
fn reserved_media_cleanup_id_is_builtin_and_refused_for_users() {
    let mut c = ConfigSet::new();
    c.reload(&files(GOOD), &ok);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    let b = c.armed(MEDIA_CLEANUP_ACTION).unwrap();
    assert_eq!(b, &crate::model::media_cleanup_action());
    assert!(!b.has_command_starter());
    c.reload(
        &files(&format!(
            "[[action]]\nid = \"{MEDIA_CLEANUP_ACTION}\"\n[[action.steps]]\ntype = \"guard\"\n"
        )),
        &ok,
    );
    assert_eq!(c.errors().len(), 1, "{:?}", c.errors());
    assert!(c.errors()[0].contains("reserved"), "{:?}", c.errors());
    assert_eq!(
        c.armed(MEDIA_CLEANUP_ACTION).unwrap(),
        &crate::model::media_cleanup_action()
    );
}

/// One stage-marked action (`resources.note`, one guard step).
fn stage_action(id: &str, stage: Option<&str>) -> String {
    let marker = stage.map_or(String::new(), |s| format!("stage = \"{s}\"\n"));
    format!(
        "[[action]]\nid = \"{id}\"\n{marker}resources = {{ note = true }}\n[[action.steps]]\ntype = \"guard\"\n\n"
    )
}

/// Plan tn-review-2026-11-28-remediation WP-R1 (Decision 7): a migration-0045-shaped config —
/// every `stage-*` action marked with its own stage, and `file-as-kind` also `auto_file` —
/// loads clean, with the markers parsed to the typed stage.
#[test]
fn migration_0045_shaped_stage_markers_load_clean() {
    let mut text = stage_action("file-as-kind", Some("auto_file"));
    for s in Stage::ALL {
        text.push_str(&stage_action(s.action_id(), Some(s.as_str())));
    }
    let mut c = ConfigSet::new();
    c.reload(&files(&text), &ok);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    for s in Stage::ALL {
        assert_eq!(c.armed(s.action_id()).unwrap().stage, Some(s));
    }
    assert_eq!(
        c.armed("file-as-kind").unwrap().stage,
        Some(Stage::AutoFile)
    );
}

/// WP-R1: a stage's admission target whose marker is absent or names another stage is a load
/// error; a partial config (no stage actions at all, or only some) requires nothing.
#[test]
fn admission_target_needs_its_own_stage_marker() {
    for marker in [None, Some("localize")] {
        let mut c = ConfigSet::new();
        c.reload(&files(&stage_action("stage-enrich", marker)), &ok);
        assert!(c.armed("stage-enrich").is_none(), "{marker:?}");
        assert_eq!(c.errors().len(), 1, "{:?}", c.errors());
        assert!(
            c.errors()[0].contains("admission target and needs stage = \"enrich\""),
            "{:?}",
            c.errors()
        );
    }
    let mut c = ConfigSet::new();
    let partial = stage_action("stage-localize", Some("localize")) + GOOD;
    c.reload(&files(&partial), &ok);
    assert!(c.errors().is_empty(), "{:?}", c.errors());
    assert!(c.armed("stage-enrich").is_none());
}
