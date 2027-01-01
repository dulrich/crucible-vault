//! The replica's request table, its kept view results and its error answers (plan
//! multi-host-replica WP-7). The link itself is tested over real daemons in `runner/tests_hub.rs`.

use cv_protocol::METHOD_NAMES;

use super::*;

/// One request of every method; params are the least that parse.
fn all_requests() -> Vec<Request> {
    METHOD_NAMES
        .iter()
        .map(|m| {
            let params = match *m {
                "hello" => json!({"protocol_version": 1, "client": "c"}),
                "subscribe" => json!({"topics": []}),
                "write_note" => json!({"path": "a", "content": "", "base_hash": ""}),
                "create_note" => json!({"path": "a", "content": ""}),
                "write_attachment" => json!({"note_path": "a", "ext": "png", "data_base64": ""}),
                "rename" => json!({"from": "a", "to": "b"}),
                "delete"
                | "delete_preview"
                | "delete_note"
                | "image_description"
                | "bind_note"
                | "note_stages_by_path" => json!({"path": "a"}),
                "run_action" => json!({"action_id": "a"}),
                "job" | "cancel" | "job_retry" | "job_timeline" => json!({"job_id": "j"}),
                "uri" => json!({"url": "obsidian://x"}),
                "view_run" => json!({"view_id": "tracked"}),
                "lookup_geocode" => json!({"query": "q"}),
                "lookup_models" => json!({"provider": "p"}),
                "lookup_channels" => json!({"ids": []}),
                "search" => json!({"query": "q", "limit": 1}),
                "note_stages" | "locate_note" | "propose_source" => json!({"id": 1}),
                "resolve_removals" => {
                    json!({"id": 1, "base_hash": "h", "op": {"form": "all", "verdict": "keep"}})
                }
                "tracker_item_set_status" => {
                    json!({"source_kind": "k", "source_key": "s", "item_id": "i"})
                }
                "note_set_bool" => json!({"path": "a", "key": "k", "value": true}),
                "memory_report" => {
                    json!({"rss_kb": 1, "pss_kb": 1, "uss_kb": 1, "pid": 1, "client": "c"})
                }
                "tracker_seed" => json!({"before": "2026-01-01"}),
                "tracker_backfill" => json!({"source": "a"}),
                "intake_retry" => json!({"id": 1, "path": "a"}),
                "vault_apply" => json!({"commit": "a"}),
                "image_narrative" => json!({"md5s": []}),
                "deliver_removal_labels" => json!({"labels": []}),
                "deliver_mail" => json!({"data_base64": ""}),
                _ => json!({}),
            };
            let unit = json!({ "method": m });
            serde_json::from_value(json!({"method": m, "params": params}))
                .or_else(|_| serde_json::from_value(unit))
                .unwrap_or_else(|e| panic!("{m}: {e}"))
        })
        .collect()
}

#[test]
fn every_request_has_its_pinned_route() {
    const HUB: &[&str] = &[
        "intake_list",
        "note_stages",
        "image_description",
        "search",
        "tracker_item_set_status",
        "status",
        "learned_hosts",
        "view_run",
    ];
    const REFUSED: &[(&str, &str)] = &[
        ("reconcile_intake", "action \"intake-reconcile\""),
        ("restore_stripped", "action \"intake-reconcile\""),
        ("tracker_seed", "action \"tracker-seed\""),
        ("tracker_backfill", "action \"track-blogs\""),
        ("intake_retry", "intake retry"),
        ("note_stages_by_path", "request \"note_stages_by_path\""),
        ("image_narrative", "request \"image_narrative\""),
        (
            "deliver_removal_labels",
            "request \"deliver_removal_labels\"",
        ),
        ("deliver_mail", "request \"deliver_mail\""),
    ];
    const LOCAL: &[&str] = &[
        "hello",
        "subscribe",
        "write_note",
        "create_note",
        "write_attachment",
        "rename",
        "delete",
        "delete_preview",
        "delete_note",
        "actions_list",
        "run_action",
        "job",
        "cancel",
        "jobs_list",
        "job_retry",
        "jobs_stats",
        "job_timeline",
        "uri",
        "views_list",
        "lookup_currencies",
        "lookup_geocode",
        "lookup_models",
        "lookup_channels",
        "note_set_bool",
        "memory_report",
        "bind_note",
        "locate_note",
        "propose_source",
        "resolve_removals",
        "next_fold_note",
        "vault_apply",
    ];
    assert_eq!(HUB.len() + REFUSED.len() + LOCAL.len(), METHOD_NAMES.len());
    for req in all_requests() {
        let m = req.method();
        let want = if HUB.contains(&m) {
            Route::Hub
        } else if let Some((_, subject)) = REFUSED.iter().find(|(n, _)| *n == m) {
            Route::Refused(subject)
        } else {
            assert!(LOCAL.contains(&m), "{m} is in no list");
            Route::Local
        };
        assert_eq!(route(&req, |id| id == "tracked"), want, "{m}");
        if m == "view_run" {
            assert_eq!(route(&req, |_| false), Route::Local, "a view of the index");
        }
    }
}

fn keep(c: &mut ViewCache, key: &str, bytes: usize) {
    // `{"p":""}` and the key around the padding.
    let json = json!({"p": "x".repeat(bytes - key.len() - 8)}).to_string();
    c.put(key.into(), json, 7);
}

#[test]
fn kept_views_are_bounded_by_count_and_by_bytes() {
    let mut c = ViewCache::default();
    assert_eq!(c.stale("a"), None);
    c.put("a".into(), json!({"groups": []}).to_string(), 7);
    assert_eq!(
        c.stale("a"),
        Some(json!({"groups": [], "stale_since_ms": 7}))
    );
    c.put("a".into(), json!({"groups": [1]}).to_string(), 8);
    assert_eq!(
        c.stale("a"),
        Some(json!({"groups": [1], "stale_since_ms": 8})),
        "replaced"
    );
    assert_eq!(c.entries.len(), 1);

    let mut c = ViewCache::default();
    for i in 0..MAX_VIEWS {
        c.put(i.to_string(), "{}".into(), 1);
    }
    assert!(c.stale("0").is_some(), "now the most recently used");
    c.put("new".into(), "{}".into(), 1);
    assert_eq!(c.entries.len(), MAX_VIEWS);
    assert!(c.stale("0").is_some() && c.stale("new").is_some());
    assert!(c.stale("1").is_none(), "the least recently used went");

    let mut c = ViewCache::default();
    let third = MAX_VIEW_BYTES / 3;
    for key in ["a", "b", "c"] {
        keep(&mut c, key, third);
    }
    assert_eq!((c.entries.len(), c.bytes), (3, 3 * third));
    keep(&mut c, "d", third);
    assert_eq!((c.entries.len(), c.bytes), (3, 3 * third));
    assert!(c.stale("a").is_none() && c.stale("d").is_some());
    let left: usize = c.entries.iter().map(CachedView::bytes).sum();
    assert_eq!(c.bytes, left);
    keep(&mut c, "huge", MAX_VIEW_BYTES + 1);
    assert!(c.stale("huge").is_none());
    assert!(c.stale("d").is_some(), "it drops none of the others");
    let left: usize = c.entries.iter().map(CachedView::bytes).sum();
    assert_eq!(c.bytes, left);
    assert!(c.bytes <= MAX_VIEW_BYTES);
}

#[test]
fn without_the_hub_a_request_is_unavailable_and_the_hubs_own_error_passes() {
    let e = offline(HubError::unreachable("the connection was closed"));
    assert_eq!(e.code, error_codes::UNAVAILABLE);
    assert_eq!(
        e.message,
        "the hub is not reachable: the connection was closed"
    );
    let e = offline(HubError::Incompatible {
        reason: "it runs another version, which does not know the request".into(),
    });
    assert_eq!(e.code, error_codes::UNAVAILABLE);
    let own = rpc_err(error_codes::NOT_FOUND, "unknown view");
    assert_eq!(offline(HubError::Rpc(own.clone())), own);

    let down = |socket| {
        Hub::new(socket, HubTimes::default())
            .up()
            .unwrap_err()
            .reason()
    };
    assert_eq!(down(None), "CV_HUB_SOCKET is not set");
    assert_eq!(down(Some("/s".into())), "not connected yet");
}
