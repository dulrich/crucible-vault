//! Plan multi-host-replica WP-8: the replica's status item, conflict list, repeated view results,
//! offline search, hub-only actions, learned hosts and image descriptions, over `FakeDaemon`.

use std::sync::{Arc, Mutex};

use chrono::FixedOffset;
use cv_protocol::{
    ActionInfo, HubStatus, LearnedHost, ParamKind, ParamSpec, Role, StatusResult, SyncResult,
    SyncStatus, ViewResult, error_codes,
};
use serde_json::json;

use super::support::{feed, notice, queued, setup, type_x};
use crate::app::App;
use crate::app::host::{HostState, Segment, stale_line, status_rows, status_segments};
use crate::context_menu::{Item, MenuMsg, Target};
use crate::daemon::{DaemonClient, FakeDaemon};
use crate::message::{
    HostMsg, IntakeChipMsg, Message, PaletteMsg, PanelsMsg, ReadingMsg, StatusMsg, ViewsMsg,
};
use crate::palette::EntryId;
use crate::settings::{Section, SettingsMsg};

const NOW: u64 = 1_800_000_000;

fn hub(reachable: bool) -> HubStatus {
    HubStatus {
        reachable,
        reason: (!reachable).then(|| "no socket".to_owned()),
        last_contact_ms: (!reachable).then_some(0),
        verdicts_waiting: 3,
        mail_waiting: None,
    }
}

fn read(result: SyncResult, last_success: Option<u64>) -> SyncStatus {
    SyncStatus::Read {
        result,
        last_run: NOW,
        last_success,
        copies: 0,
    }
}

fn status(role: Option<Role>, hub: Option<HubStatus>) -> StatusResult {
    StatusResult {
        generation: 1,
        queue: std::collections::BTreeMap::new(),
        config_errors: vec![],
        services: vec![],
        tracker_items: None,
        link_records: None,
        memory: None,
        intake: None,
        automation: None,
        role,
        sync: None,
        hub,
    }
}

fn replica_state(sync: Option<SyncStatus>, hub_reachable: bool, copies: usize) -> HostState {
    HostState {
        role: Some(Role::Replica),
        sync,
        hub: Some(hub(hub_reachable)),
        copies: (0..copies).map(|i| format!("c{i}.md")).collect(),
        ..HostState::default()
    }
}

fn boot(app: &mut App) {
    let _ = app.boot_task();
    app.pump();
}

/// A booted app whose daemon answers as a replica.
fn replica(notes: &[&str]) -> (tempfile::TempDir, Arc<FakeDaemon>, App) {
    let (tmp, d, mut app) = setup(notes);
    d.set_status_reply(Some(Ok(status(Some(Role::Replica), Some(hub(true))))))
        .expect("script");
    boot(&mut app);
    (tmp, d, app)
}

fn calls(d: &FakeDaemon) -> usize {
    d.host_status_calls().expect("calls")
}

fn invalidate_views(app: &mut App) {
    feed(
        app,
        vec![cv_protocol::Notification::ViewsInvalidated { view_ids: vec![] }],
    );
}

/// Reopens the local index on the current generation, as `index_generation` does in the app.
fn reindex(d: &FakeDaemon) {
    d.index().on_generation(u64::MAX).expect("reopen");
}

fn texts(segments: &[Segment]) -> String {
    segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[test]
fn status_item_text_in_every_state() {
    let line = |s: &HostState| texts(&status_segments(s, NOW));
    let ok = replica_state(Some(read(SyncResult::Ok, Some(NOW - 250))), true, 2);
    assert_eq!(
        line(&ok),
        "replica · synced 4 min ago · hub reachable · 2 conflict copies"
    );
    assert!(status_segments(&ok, NOW).iter().all(|s| !s.warn));
    let down = replica_state(Some(read(SyncResult::Ok, Some(NOW - 5))), false, 1);
    assert_eq!(
        line(&down),
        "replica · synced just now · hub unreachable · 1 conflict copy"
    );
    let warned: Vec<_> = status_segments(&down, NOW)
        .into_iter()
        .filter(|s| s.warn)
        .collect();
    assert_eq!(texts(&warned), "hub unreachable");
    for (sync, want) in [
        (None, "not synced yet"),
        (
            Some(SyncStatus::Unreadable { reason: "x".into() }),
            "sync state unreadable",
        ),
        (
            Some(read(SyncResult::Failed, Some(NOW - 7200))),
            "sync failed, last success 2 h ago",
        ),
        (
            Some(read(SyncResult::Waiting, None)),
            "sync waiting, never succeeded",
        ),
        (
            Some(read(SyncResult::Busy, Some(NOW - 60))),
            "sync busy, last success 1 min ago",
        ),
        (
            Some(read(SyncResult::Later, Some(NOW - 3 * 86_400))),
            "sync postponed, last success 3 days ago",
        ),
        (
            Some(read(SyncResult::Unreachable, None)),
            "sync unreachable, never succeeded",
        ),
        (Some(read(SyncResult::Ok, None)), "never synced"),
    ] {
        let s = replica_state(sync, true, 0);
        assert_eq!(line(&s), format!("replica · {want} · hub reachable"));
    }
    for role in [None, Some(Role::Hub)] {
        let s = HostState {
            role,
            copies: vec!["c.md".into()],
            ..HostState::default()
        };
        assert!(status_segments(&s, NOW).is_empty());
        assert!(status_rows(&s, NOW, &chrono::Utc).is_empty());
    }
}

#[test]
fn stale_line_and_status_rows_use_the_given_time_zone() {
    let tz = FixedOffset::east_opt(3600).expect("offset");
    assert_eq!(
        stale_line(0, &tz),
        "hub not reachable: as of 1970-01-01 01:00"
    );
    assert_eq!(
        stale_line(i64::MAX, &tz),
        "hub not reachable: as of an unknown time"
    );
    let rows = status_rows(&replica_state(None, false, 0), NOW, &tz);
    assert_eq!(
        rows,
        [
            ("Role", "replica".to_owned()),
            ("Last sync", "not synced yet".to_owned()),
            (
                "Hub",
                "unreachable: no socket (last contact 1970-01-01 01:00)".to_owned()
            ),
            ("Verdicts waiting", "3".to_owned()),
        ]
    );
    let up = status_rows(&replica_state(None, true, 0), NOW, &tz);
    assert_eq!(up[2], ("Hub", "reachable".to_owned()));
}

#[test]
fn a_hub_or_an_older_daemon_has_no_item_no_tick_and_one_fetch() {
    for role in [None, Some(Role::Hub)] {
        let (_tmp, d, mut app) = setup(&[]);
        d.set_status_reply(Some(Ok(status(role, None))))
            .expect("script");
        boot(&mut app);
        assert_eq!(calls(&d), 1);
        assert!(status_segments(&app.host, NOW).is_empty());
        assert_eq!(app.host_subscription().units(), 0);
        invalidate_views(&mut app);
        let _ = app.send(Message::Host(HostMsg::Tick));
        assert_eq!(calls(&d), 1);
    }
}

#[test]
fn a_failed_first_status_is_asked_again_until_answered() {
    let (_tmp, d, mut app) = setup(&[]);
    d.set_status_reply(Some(Err(error_codes::UNAVAILABLE)))
        .expect("script");
    boot(&mut app);
    assert!(status_segments(&app.host, NOW).is_empty());
    d.set_status_reply(Some(Ok(status(Some(Role::Replica), Some(hub(true))))))
        .expect("script");
    invalidate_views(&mut app);
    assert_eq!(calls(&d), 2);
    assert!(!status_segments(&app.host, NOW).is_empty());
}

#[test]
fn a_replica_ticks_refetches_and_keeps_one_fetch_in_flight() {
    let (_tmp, d, mut app) = replica(&[]);
    assert_eq!(calls(&d), 1);
    assert!(app.host.is_replica());
    assert_eq!(app.host_subscription().units(), 1);
    let _ = app.view();
    invalidate_views(&mut app);
    assert_eq!(calls(&d), 2);
    let _ = app.send(Message::Host(HostMsg::Tick));
    assert_eq!(calls(&d), 3);
    // With one out, a second tick asks nothing and an invalidation asks once more after it.
    let _ = app.update(Message::Host(HostMsg::Tick));
    let _ = app.update(Message::Host(HostMsg::Tick));
    assert_eq!(calls(&d), 4);
    let _ = app.update(Message::Status(StatusMsg::Notification(
        cv_protocol::Notification::ViewsInvalidated { view_ids: vec![] },
    )));
    assert_eq!(calls(&d), 4);
    app.pump();
    assert_eq!(calls(&d), 5);
}

#[test]
fn a_reconnect_with_the_status_page_open_makes_one_host_fetch() {
    let (_tmp, d, mut app) = setup(&[]);
    d.set_status_reply(Some(Ok(status(Some(Role::Hub), None))))
        .expect("script");
    boot(&mut app);
    let _ = app.send(Message::Settings(SettingsMsg::Open));
    let _ = app.send(Message::Settings(SettingsMsg::Section(Section::Status)));
    let before = calls(&d);
    let dc = Arc::clone(&d) as Arc<dyn DaemonClient>;
    let connector: crate::daemon::Connector = Arc::new(move || Ok(Arc::clone(&dc)));
    app.status.reconnecting = true;
    let conn = crate::daemon::connect(&connector).expect("connect");
    let _ = app.send(Message::Status(StatusMsg::Connected(Ok(conn))));
    // One for the host state, one for the page.
    assert_eq!(calls(&d), before + 2);
}

#[test]
fn a_late_answer_of_an_earlier_connection_is_dropped() {
    let (_tmp, d, mut app) = replica(&[]);
    let _ = app.update(Message::Host(HostMsg::Tick));
    let late = queued(&mut app);
    let dc = Arc::clone(&d) as Arc<dyn DaemonClient>;
    let connector: crate::daemon::Connector = Arc::new(move || Ok(Arc::clone(&dc)));
    d.set_status_reply(Some(Ok(status(Some(Role::Hub), None))))
        .expect("script");
    app.status.reconnecting = true;
    let conn = crate::daemon::connect(&connector).expect("connect");
    let _ = app.send(Message::Status(StatusMsg::Connected(Ok(conn))));
    assert_eq!(app.host.role, Some(Role::Hub), "one fetch per connection");
    for m in late {
        let _ = app.send(m);
    }
    assert_eq!(app.host.role, Some(Role::Hub));
}

#[test]
fn a_hub_reads_the_conflict_copies_again_with_the_status_page() {
    let (_tmp, d, mut app) = setup(&[]);
    d.set_status_reply(Some(Ok(status(Some(Role::Hub), None))))
        .expect("script");
    boot(&mut app);
    assert!(app.host.copies.is_empty());
    d.create_note("copy.md", "---\nconflict-of: plain.md\n---\nbody")
        .expect("create");
    reindex(&d);
    let _ = app.send(Message::Settings(SettingsMsg::Section(Section::Status)));
    assert_eq!(app.host.copies, ["copy.md"]);
}

#[test]
fn conflict_copies_are_listed_by_path_and_open() {
    let (_tmp, d, mut app) = setup(&[]);
    for p in ["z/copy.md", "a/copy.md", "plain.md"] {
        let body = if p == "plain.md" {
            "body"
        } else {
            "---\nconflict-of: plain.md\n---\nbody"
        };
        d.create_note(p, body).expect("create");
    }
    reindex(&d);
    d.set_status_reply(Some(Ok(status(Some(Role::Replica), Some(hub(true))))))
        .expect("script");
    boot(&mut app);
    assert_eq!(app.host.copies, ["a/copy.md", "z/copy.md"]);
    let _ = app.send(Message::Host(HostMsg::OpenStatus));
    assert_eq!(app.settings.section, Section::Status);
    let _ = app.view();
    let _ = app.send(Message::Host(HostMsg::Open("z/copy.md".into())));
    assert_eq!(
        app.active_tab().and_then(|t| t.path(&app.docs)),
        Some("z/copy.md")
    );
    assert_eq!(crate::settings::status::left_out(200), None);
    assert_eq!(
        crate::settings::status::left_out(203).as_deref(),
        Some("3 more not listed")
    );
}

const VIEW: &str = "intake#All";

fn view_result(stale_since_ms: Option<i64>) -> ViewResult {
    let key = views::result::TrackerKey {
        source_kind: "youtube".into(),
        source_key: "UC1".into(),
        item_id: "v1".into(),
    }
    .encode();
    let mut v = json!({
        "kind": "table",
        "columns": [{"key": "status", "label": "Done", "role": {"kind": "status"}}],
        "groups": [{"rows": [{"key": key, "cells": [{"t": "text", "v": "x"}]}], "summaries": []}],
        "summaries": [],
        "notices": []
    });
    if let Some(ms) = stale_since_ms {
        v["stale_since_ms"] = json!(ms);
    }
    ViewResult(v)
}

fn need(app: &mut App) {
    let _ = app.send(Message::Views(ViewsMsg::Need {
        id: VIEW.into(),
        host: None,
    }));
}

#[test]
fn a_repeated_view_result_has_read_only_status_until_a_new_one() {
    let (_tmp, d, mut app) = replica(&[]);
    d.set_view_result(VIEW, view_result(Some(1000)))
        .expect("script");
    need(&mut app);
    let stale = |app: &App| match app.views.get(VIEW, None).map(|e| &e.state) {
        Some(crate::views::State::Ready(d)) => d.stale_since_ms,
        other => panic!("not ready: {other:?}"),
    };
    assert_eq!(stale(&app), Some(1000));
    let key = views::result::TrackerKey {
        source_kind: "youtube".into(),
        source_key: "UC1".into(),
        item_id: "v1".into(),
    }
    .encode();
    // A click, and a pick from a menu that was opened before.
    let _ = app.send(Message::Views(ViewsMsg::SetStatus {
        key: key.clone(),
        status: None,
    }));
    let _ = app.send(Message::Menu(MenuMsg::Open(
        Target::TrackerStatus { key: key.clone() },
        iced::Point::ORIGIN,
    )));
    let _ = app.send(Message::Menu(MenuMsg::Choose(Item::TaskStatus('/'))));
    assert!(d.status_calls().expect("calls").is_empty());
    assert_eq!(
        notice(&app),
        Some("hub not reachable: the status cannot be changed")
    );
    d.set_view_result(VIEW, view_result(None)).expect("script");
    invalidate_views(&mut app);
    need(&mut app);
    assert_eq!(stale(&app), None);
    let _ = app.send(Message::Views(ViewsMsg::SetStatus { key, status: None }));
    assert_eq!(d.status_calls().expect("calls").len(), 1);
}

#[test]
fn an_unconfirmed_status_change_says_so_first_and_asks_the_view_again() {
    let (_tmp, d, mut app) = replica(&[]);
    d.set_view_result(VIEW, view_result(None)).expect("script");
    need(&mut app);
    let plain = "daemon error -1: no such item";
    let _ = app.send(Message::Views(ViewsMsg::StatusSet(Err(plain.into()))));
    assert_eq!(
        notice(&app),
        Some(format!("status change failed: {plain}").as_str())
    );
    need(&mut app);
    assert_eq!(d.view_calls().expect("calls").len(), 1);
    let error = "daemon error -1: the hub is not reachable: closed; the change is not confirmed \
                 and may have been made";
    let _ = app.send(Message::Views(ViewsMsg::StatusSet(Err(error.into()))));
    let n = app.status.notice.as_ref().expect("notice");
    assert!(n.inline().starts_with("not confirmed, may have been made"));
    assert!(n.text.ends_with(error), "the daemon's text in full");
    need(&mut app);
    assert_eq!(d.view_calls().expect("calls").len(), 2);
}

#[test]
fn offline_search_results_say_so() {
    let (_tmp, d, mut app) = replica(&[]);
    for offline in [true, false] {
        d.set_search_result(cv_protocol::SearchResult {
            hits: vec![cv_protocol::SearchHit {
                path: "a.md".into(),
                title: "A".into(),
                heading: String::new(),
                snippet: String::new(),
                score: 1.0,
            }],
            semantic: false,
            offline,
        })
        .expect("script");
        let _ = app.send(Message::Panels(PanelsMsg::SearchInput(format!(
            "{offline}"
        ))));
        let seq = app.panels.search.seq;
        let _ = app.send(Message::Panels(PanelsMsg::SearchDue(seq)));
        assert_eq!(app.panels.search.offline, offline);
        assert_eq!(app.panels.search.results.len(), 1);
        let _ = app.view();
    }
}

type Runs = Arc<Mutex<Vec<String>>>;

fn register(d: &FakeDaemon, runs: &Runs, id: &str, hub_only: bool, params: bool) {
    let info = ActionInfo {
        id: id.into(),
        title: format!("Run {id}"),
        group: None,
        keys: if id == "hubbed" {
            vec!["Ctrl+Alt+H".into()]
        } else {
            vec![]
        },
        params: params
            .then(|| ParamSpec {
                name: "p".into(),
                label: "P".into(),
                kind: ParamKind::Text,
                required: true,
                choices: vec![],
                default: None,
            })
            .into_iter()
            .collect(),
        needs: vec![],
        durable: false,
        hub_only,
    };
    let (runs, id) = (Arc::clone(runs), id.to_owned());
    d.register_action(
        info,
        Arc::new(move |_| {
            runs.lock().expect("lock").push(id.clone());
            Ok(None)
        }),
    )
    .expect("register");
}

#[test]
fn a_hub_only_action_runs_by_no_route_and_saves_nothing() {
    let (_tmp, d, mut app) = setup(&["n.md"]);
    let runs: Runs = Runs::default();
    register(&d, &runs, "hubbed", true, false);
    register(&d, &runs, "asks", true, true);
    register(&d, &runs, "lint-note", true, false);
    register(&d, &runs, "local", false, false);
    d.set_status_reply(Some(Ok(status(Some(Role::Replica), Some(hub(true))))))
        .expect("script");
    boot(&mut app);
    type_x(&mut app);
    let dirty = |app: &App| app.docs.get("n.md").expect("doc").buffer.is_dirty();
    assert!(dirty(&app));

    let entry = |app: &App, id: &str| {
        let i = app
            .palette
            .entries
            .iter()
            .position(|e| e.id == EntryId::Action(id.into()))
            .expect("listed");
        (i, app.palette.entries[i].group.clone())
    };
    assert_eq!(entry(&app, "hubbed").1, "Actions · hub only");
    assert_eq!(entry(&app, "local").1, "Actions");

    let routes = [
        ("Run hubbed", PaletteMsg::Pick(entry(&app, "hubbed").0)),
        (
            "Run hubbed",
            PaletteMsg::Key(crate::palette::chord::parse("Ctrl+Alt+H").expect("chord")),
        ),
        ("Run asks", PaletteMsg::Pick(entry(&app, "asks").0)),
        (
            "Run lint-note",
            PaletteMsg::Key(crate::palette::chord::parse("Ctrl+R").expect("chord")),
        ),
    ];
    for (title, route) in routes {
        app.status.notice = None;
        let _ = app.send(Message::Palette(PaletteMsg::Open));
        let _ = app.send(Message::Palette(route));
        assert_eq!(
            notice(&app),
            Some(format!("{title} runs on the hub only").as_str())
        );
        assert!(app.palette.prompt.is_none() && !app.palette.open);
        assert!(dirty(&app), "{title}: nothing saved");
    }
    assert!(runs.lock().expect("lock").is_empty());
    let _ = app.send(Message::Palette(PaletteMsg::Pick(entry(&app, "local").0)));
    assert_eq!(*runs.lock().expect("lock"), ["local"]);
}

#[test]
fn a_replica_offers_no_intake_retry() {
    let failed = crate::app::intake_chip::ChipState::Failed(
        cv_protocol::Stage::parse("enrich").expect("stage"),
    );
    let (_tmp, _d, app) = setup(&[]);
    assert!(app.offers_retry(&failed));
    let (_tmp, d, mut app) = replica(&["n.md"]);
    assert!(!app.offers_retry(&failed));
    let _ = app.send(Message::IntakeChip(IntakeChipMsg::Retry));
    assert!(d.retry_calls().expect("calls").is_empty());
}

#[test]
fn learned_hosts_come_by_request_and_stay_without_the_hub() {
    let (_tmp, d, mut app) = setup(&[]);
    let host = LearnedHost {
        host: "example.org".into(),
        publication: "P".into(),
        first_ms: 1,
        evidence: "rss-link".into(),
    };
    let enter = |app: &mut App| {
        let _ = app.send(Message::Settings(SettingsMsg::Section(Section::Status)));
        let _ = app.send(Message::Settings(SettingsMsg::Section(Section::Sources)));
    };
    let _ = app.send(Message::Settings(SettingsMsg::Open));
    d.set_learned_reply(Some(Ok(vec![host.clone()])))
        .expect("script");
    enter(&mut app);
    assert_eq!(app.settings.sources.learned, std::slice::from_ref(&host));
    assert!(!app.settings.sources.hub_unreachable);

    d.set_learned_reply(Some(Err(error_codes::UNAVAILABLE)))
        .expect("script");
    enter(&mut app);
    assert_eq!(app.settings.sources.learned, [host]);
    assert!(app.settings.sources.hub_unreachable);
    let _ = app.view();

    d.set_learned_reply(Some(Err(error_codes::METHOD_NOT_FOUND)))
        .expect("script");
    enter(&mut app);
    assert!(app.settings.sources.learned.is_empty());
    assert!(!app.settings.sources.hub_unreachable);
}

#[test]
fn an_unavailable_image_description_is_asked_again_and_no_other_error_is() {
    let (_tmp, d, mut app) = setup(&[]);
    let dc = Arc::clone(&d) as Arc<dyn DaemonClient>;
    for (key, code, asked_again) in [
        ("a.png", error_codes::UNAVAILABLE, true),
        ("b.png", error_codes::NOT_FOUND, false),
    ] {
        d.set_description_reply(key, Err(code)).expect("script");
        assert_eq!(app.reading.describe_task(&dc, key).units(), 1);
        assert_eq!(
            app.reading.describe_task(&dc, key).units(),
            0,
            "one request in flight"
        );
        let answer = crate::reading::description_answer(key.into(), dc.image_description(key));
        assert_eq!(
            matches!(answer, ReadingMsg::ImageUnavailable { .. }),
            asked_again
        );
        let _ = app.send(Message::Reading(answer));
        assert_eq!(
            app.reading.describe_task(&dc, key).units() == 1,
            asked_again,
            "{key}"
        );
    }
}
