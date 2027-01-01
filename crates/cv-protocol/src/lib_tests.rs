use super::*;
use serde::de::DeserializeOwned;
use serde_json::json;

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) -> Value {
    let s = serde_json::to_string(v).expect("serialize");
    let back: T = serde_json::from_str(&s).expect("deserialize");
    assert_eq!(&back, v);
    serde_json::from_str(&s).expect("value")
}

#[test]
fn hello_request_wire_shape() {
    let req = RpcRequest::new(
        RpcId::Num(1),
        Request::Hello(HelloParams {
            protocol_version: PROTOCOL_VERSION,
            client: "cv".into(),
        }),
    );
    let v = round_trip(&req);
    assert_eq!(
        v,
        json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol_version":2,"client":"cv"}})
    );
}

#[test]
fn unit_requests_round_trip() {
    for call in [
        Request::ActionsList,
        Request::Status,
        Request::ViewsList,
        Request::LookupCurrencies,
    ] {
        round_trip(&RpcRequest::new(RpcId::Str("a".into()), call));
    }
}

#[test]
fn all_requests_round_trip() {
    let calls = vec![
        Request::Subscribe(SubscribeParams {
            topics: vec![Topic::FileChanged, Topic::ViewsInvalidated],
        }),
        Request::WriteNote(WriteNoteParams {
            id: None,
            path: "a.md".into(),
            content: "x".into(),
            base_hash: "h".into(),
        }),
        Request::CreateNote(CreateNoteParams {
            path: "b.md".into(),
            content: String::new(),
        }),
        Request::WriteAttachment(WriteAttachmentParams {
            note_path: "b.md".into(),
            ext: "png".into(),
            data_base64: "AA==".into(),
        }),
        Request::Rename(RenameParams {
            id: None,
            from: "a.md".into(),
            to: "c.md".into(),
        }),
        Request::Delete(DeleteParams {
            id: None,
            path: "c.md".into(),
            mode: DeleteMode::Permanent,
        }),
        Request::DeletePreview(PathParams {
            id: None,
            path: "c.md".into(),
        }),
        Request::DeleteNote(DeleteNoteParams {
            id: None,
            path: "c.md".into(),
            attachments: vec!["img.png".into()],
            mode: DeleteMode::Trash,
        }),
        Request::RunAction(RunActionParams {
            action_id: "capture.daily".into(),
            params: serde_json::Map::from_iter([("k".to_owned(), json!("v"))]),
            context: ActionContext {
                active_path: Some("a.md".into()),
                line: Some(3),
                ..ActionContext::default()
            },
        }),
        Request::Job(JobIdParams {
            job_id: "j1".into(),
        }),
        Request::Cancel(JobIdParams {
            job_id: "j1".into(),
        }),
        Request::JobsList(JobsListParams {
            status: Some("deferred".into()),
            job_type: Some("t".into()),
            limit: Some(5),
            offset: Some(1),
            recent_first: Some(false),
        }),
        Request::JobsList(JobsListParams::default()),
        Request::JobsStats(JobsStatsParams {
            job_type: Some("t".into()),
            since_ms: Some(5),
        }),
        Request::JobsStats(JobsStatsParams::default()),
        Request::JobTimeline(JobIdParams {
            job_id: "j1".into(),
        }),
        Request::JobRetry(JobIdParams {
            job_id: "j1".into(),
        }),
        Request::IntakeList(IntakeListParams {
            omit_note_ids: false,
            source_kind: Some("youtube".into()),
            source_key: Some("ch".into()),
            day: Some("2026-10-15".into()),
            outcome: Some("line".into()),
            limit: Some(2),
            offset: Some(0),
        }),
        Request::Uri(UriParams {
            url: "obsidian://new?file=x".into(),
        }),
        Request::ViewRun(ViewRunParams {
            view_id: "v".into(),
            this_path: None,
            sort: None,
            select: None,
        }),
    ];
    for (i, call) in calls.into_iter().enumerate() {
        round_trip(&RpcRequest::new(RpcId::Num(i as u64), call));
    }
}

#[test]
fn delete_without_mode_is_trash() {
    let v: RpcRequest = serde_json::from_value(
        json!({"jsonrpc":"2.0","id":1,"method":"delete","params":{"path":"a.md"}}),
    )
    .expect("parse");
    assert_eq!(
        v.call,
        Request::Delete(DeleteParams {
            id: None,
            path: "a.md".into(),
            mode: DeleteMode::Trash,
        })
    );
    let v: RpcRequest = serde_json::from_value(
        json!({"jsonrpc":"2.0","id":2,"method":"delete_note","params":{"path":"a.md"}}),
    )
    .expect("parse");
    let Request::DeleteNote(p) = v.call else {
        panic!("wrong variant")
    };
    assert_eq!(p.mode, DeleteMode::Trash);
    assert!(p.attachments.is_empty());
}

#[test]
fn run_action_defaults_context_and_params() {
    let v: RpcRequest = serde_json::from_value(
        json!({"jsonrpc":"2.0","id":2,"method":"run_action","params":{"action_id":"x"}}),
    )
    .expect("parse");
    let Request::RunAction(p) = v.call else {
        panic!("wrong variant")
    };
    assert!(p.params.is_empty());
    assert_eq!(p.context, ActionContext::default());
}

#[test]
fn responses_round_trip() {
    let ok = RpcResponse {
        jsonrpc: JSONRPC_VERSION.into(),
        id: RpcId::Num(1),
        outcome: RpcOutcome::Result(json!({"hash":"abc"})),
    };
    assert_eq!(
        round_trip(&ok),
        json!({"jsonrpc":"2.0","id":1,"result":{"hash":"abc"}})
    );
    let err = RpcResponse {
        jsonrpc: JSONRPC_VERSION.into(),
        id: RpcId::Num(2),
        outcome: RpcOutcome::Error(RpcError {
            code: error_codes::VERSION_MISMATCH,
            message: "index_schema mismatch".into(),
            data: None,
        }),
    };
    round_trip(&err);
}

#[test]
fn search_wire_shapes() {
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(1),
        Request::Search(SearchParams {
            query: "dragons".into(),
            limit: 50,
        }),
    ));
    assert_eq!(v["method"], "search");
    assert_eq!(v["params"], json!({"query": "dragons", "limit": 50}));
    let v = round_trip(&SearchResult {
        offline: false,
        hits: vec![SearchHit {
            path: "n/a.md".into(),
            title: "A".into(),
            heading: "H".into(),
            snippet: "s".into(),
            score: 0.5,
        }],
        semantic: true,
    });
    assert_eq!(
        v,
        json!({"hits": [{"path": "n/a.md", "title": "A", "heading": "H", "snippet": "s", "score": 0.5}], "semantic": true})
    );
}

#[test]
fn lookup_wire_shapes() {
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(1),
        Request::LookupModels(LookupModelsParams {
            provider: "local".into(),
        }),
    ));
    assert_eq!(v["method"], "lookup_models");
    assert_eq!(v["params"], json!({"provider": "local"}));
    round_trip(&RpcRequest::new(
        RpcId::Num(2),
        Request::LookupGeocode(LookupGeocodeParams {
            query: "aus".into(),
        }),
    ));
    round_trip(&RpcRequest::new(
        RpcId::Num(3),
        Request::LookupChannels(LookupChannelsParams {
            ids: vec!["UC1".into()],
        }),
    ));
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(5),
        Request::TrackerItemSetStatus(TrackerItemSetStatusParams {
            source_kind: "youtube".into(),
            source_key: "UC1".into(),
            item_id: "v1".into(),
            status: Some('/'),
        }),
    ));
    assert_eq!(v["method"], "tracker_item_set_status");
    assert_eq!(
        v["params"],
        json!({"source_kind": "youtube", "source_key": "UC1", "item_id": "v1", "status": "/"})
    );
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(6),
        Request::TrackerItemSetStatus(TrackerItemSetStatusParams {
            source_kind: "youtube".into(),
            source_key: "UC1".into(),
            item_id: "v1".into(),
            status: None,
        }),
    ));
    assert_eq!(v["params"]["status"], json!(null));
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(7),
        Request::NoteSetBool(NoteSetBoolParams {
            id: None,
            path: "a.md".into(),
            key: "read".into(),
            value: true,
        }),
    ));
    assert_eq!(v["method"], "note_set_bool");
    assert_eq!(
        v["params"],
        json!({"path": "a.md", "key": "read", "value": true})
    );
    round_trip(&NoteSetBoolResult {
        path: None,
        hash: "h".into(),
    });
    let report = MemoryReport {
        uptime_secs: 60,
        rss: Some(1 << 20),
        anon: Some(512),
        swap: None,
        hwm: Some(2 << 20),
        malloc_in_use: Some(100),
        malloc_system: Some(300),
        gauges: vec![
            GaugeValue {
                name: "g".into(),
                value: Some(3),
                error: None,
            },
            GaugeValue {
                name: "bad".into(),
                value: None,
                error: Some("lock poisoned".into()),
            },
        ],
    };
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(8),
        Request::MemoryReport(report.clone()),
    ));
    assert_eq!(v["method"], "memory_report");
    assert_eq!(v["params"].get("swap"), None);
    round_trip(&StatusResult {
        hub: None,
        generation: 1,
        queue: std::collections::BTreeMap::new(),
        config_errors: vec![],
        services: vec![],
        tracker_items: None,
        link_records: None,
        intake: None,
        automation: None,
        role: None,
        sync: None,
        memory: Some(Box::new(MemoryStatus {
            daemon: report.clone(),
            editor: Some(ReportedMemory {
                report,
                age_secs: 5,
            }),
        })),
    });
    // A minimal report (future peer omitting everything optional) still parses.
    let min: MemoryReport = serde_json::from_value(json!({})).expect("min report");
    assert_eq!(min, MemoryReport::default());
    let r = round_trip(&LookupModelsResult {
        models: vec![LookupModel {
            id: "m".into(),
            display_name: None,
        }],
        live: false,
    });
    assert_eq!(r, json!({"models": [{"id": "m"}], "live": false}));
    round_trip(&vec![LookupGeoResult {
        label: "Gotham, US".into(),
        admin1: Some("Exampleland".into()),
        country_code: "US".into(),
        lat: 30.0,
        lon: -100.0,
    }]);
    round_trip(&vec![LookupCurrency {
        code: "EUR".into(),
        name: "Euro".into(),
    }]);
    round_trip(&vec![LookupChannel {
        id: "UC1".into(),
        title: "T".into(),
    }]);
}

#[test]
fn results_round_trip() {
    round_trip(&HelloResult {
        protocol_version: 1,
        index_schema: 1,
        vault_root: "/v".into(),
        index_db: "/i.db".into(),
        state_db: "/s.db".into(),
        generation: 7,
    });
    assert_eq!(
        round_trip(&WriteNoteResult::Conflict {
            path: None,
            current_hash: "h2".into()
        }),
        json!({"conflict":{"current_hash":"h2"}})
    );
    round_trip(&WriteNoteResult::Written {
        path: None,
        hash: "h".into(),
    });
    round_trip(&CreateNoteResult {
        path: "x 1.md".into(),
    });
    round_trip(&WriteAttachmentResult {
        path: "_attachments/x/a_MD5.png".into(),
    });
    round_trip(&vec![ActionInfo {
        id: "a".into(),
        title: "A".into(),
        group: None,
        keys: vec![],
        params: vec![ParamSpec {
            name: "p".into(),
            label: "P".into(),
            kind: ParamKind::Enum,
            required: true,
            choices: vec!["x".into()],
            default: None,
        }],
        needs: vec![ContextNeed::ActivePath],
        durable: true,
        hub_only: false,
    }]);
    round_trip(&RunActionResult {
        job_id: "j".into(),
        open_path: Some("d.md".into()),
    });
    round_trip(&UriResult::Spooled);
    round_trip(&UriResult::Created {
        path: "n.md".into(),
    });
    round_trip(&StatusResult {
        hub: None,
        generation: 1,
        queue: [("pending".to_owned(), 2)].into_iter().collect(),
        config_errors: vec![],
        services: vec![ServiceHealth {
            service: "search".into(),
            state: BreakerState::Open,
            failure_score: Some(3.0),
            retry_at_ms: Some(42),
            last_reason: Some("transient Timeout".into()),
        }],
        tracker_items: Some(4),
        link_records: Some(9),
        memory: None,
        intake: None,
        automation: None,
        role: None,
        sync: None,
    });
    // Role and sync: absent keys when unset, and every shape round-trips.
    let mut synced: StatusResult = serde_json::from_value(json!({
        "generation": 1, "services": []
    }))
    .expect("status without role and sync");
    let wire = serde_json::to_value(&synced).unwrap();
    assert!(wire.get("role").is_none() && wire.get("sync").is_none());
    for (role, sync) in [
        (
            Role::Replica,
            SyncStatus::Read {
                result: SyncResult::Unreachable,
                last_run: 20,
                last_success: None,
                copies: 2,
            },
        ),
        (
            Role::Hub,
            SyncStatus::Unreadable {
                reason: "copies is missing".into(),
            },
        ),
    ] {
        synced.role = Some(role);
        synced.sync = Some(sync);
        round_trip(&synced);
    }
    // An older daemon's status (no WP-11 fields) still parses.
    let old: StatusResult = serde_json::from_value(json!({
        "mode": "live", "generation": 1, "services": [{"service": "s", "state": "closed"}]
    }))
    .expect("old status");
    assert_eq!(old.tracker_items, None);
    assert_eq!(old.memory, None);
    assert_eq!(old.services[0].failure_score, None);
    round_trip(&JobsListResult {
        jobs: vec![JobSummary {
            job_id: "j".into(),
            job_type: "t".into(),
            lane: Lane::Background,
            status: JobState::Deferred,
            service: Some("x".into()),
            attempts: 2,
            created_ms: 1,
            settled_at_ms: None,
            defer_until_ms: Some(5),
            error: Some("e".into()),
            failure_kind: None,
        }],
    });
    round_trip(&IntakeListResult {
        items: vec![IntakeItem {
            source_kind: "blog".into(),
            source_key: "f".into(),
            item_id: "i".into(),
            title: "t".into(),
            url: "u".into(),
            first_seen_ms: 1,
            day: "2026-10-15".into(),
            outcome: TrackerOutcome::Line,
            score: Some(0.5),
            full_body: Some(true),
            note_path: Some("Blog/i.md".into()),
            status: Some("x".into()),
            stages: Some(NoteStageStates {
                id: Some(NoteId(4)),
                kind: IntakeKind::Blog,
                stages: vec![NoteStage {
                    stage: Stage::Enrich,
                    state: State::Done,
                }],
            }),
        }],
    });
    round_trip(&ViewsListResult { view_ids: vec![] });
    let vr = ViewResult(json!({"rows":[]}));
    assert_eq!(round_trip(&vr), json!({"rows":[]}));
}

#[test]
fn job_status_open_path_is_additive() {
    // Old daemon payload (no open_path) still parses.
    let old: JobStatus =
        serde_json::from_value(json!({"job_id":"j","status":"done","output_paths":[]}))
            .expect("old");
    assert_eq!(old.open_path, None);
    // None is omitted, so old clients see the exact old shape.
    let v = serde_json::to_value(&old).expect("ser");
    assert!(v.get("open_path").is_none());
    // Some round-trips; an old client ignoring unknown fields still parses it.
    let new = JobStatus {
        open_path: Some("k/a.md".into()),
        ..old
    };
    assert_eq!(round_trip(&new)["open_path"], "k/a.md");
}

#[test]
fn job_status_held_note_is_additive() {
    // Old daemon payload (no hold fields) parses; None fields are omitted on the wire.
    let old: JobStatus =
        serde_json::from_value(json!({"job_id":"j","status":"running","output_paths":[]}))
            .expect("old");
    assert_eq!(old.hold, None);
    let v = serde_json::to_value(&old).expect("ser");
    assert!(v.get("held_note").is_none() && v.get("action_label").is_none());
    let held = JobStatus {
        hold: Some(NoteHold {
            path: "k/a.md".into(),
            label: "Refine".into(),
        }),
        ..old
    };
    let v = round_trip(&held);
    // Exactly the old flat shape: two top-level keys, no nested `hold`.
    assert_eq!(
        v,
        json!({"job_id":"j","status":"running","output_paths":[],
               "held_note":"k/a.md","action_label":"Refine"})
    );
    let back: JobStatus = serde_json::from_value(v).expect("back");
    assert_eq!(back, held);
    // Old JSON carrying both fields decodes to `Some`.
    let parsed: JobStatus = serde_json::from_value(json!({"job_id":"j","status":"running",
        "output_paths":[],"held_note":"k/a.md","action_label":"Refine"}))
    .expect("old held");
    assert_eq!(parsed, held);
}

#[test]
fn file_changed_from_is_optional_both_ways() {
    let old =
        r#"{"method":"file_changed","params":{"path":"a.md","kind":"renamed","origin":"daemon"}}"#;
    let n: Notification = serde_json::from_str(old).expect("old json parses");
    assert!(matches!(
        n,
        Notification::FileChanged {
            from: None,
            hash: None,
            ..
        }
    ));
    assert!(!serde_json::to_string(&n).expect("ser").contains("from"));
    let with = Notification::FileChanged {
        id: None,
        path: "b.md".into(),
        kind: ChangeKind::Renamed,
        hash: None,
        origin: Origin::Daemon,
        from: Some("a.md".into()),
        replaced_by: None,
    };
    let v = serde_json::to_value(&with).expect("ser");
    assert_eq!(v["params"]["from"], "a.md");
    assert_eq!(serde_json::from_value::<Notification>(v).expect("de"), with);
}

#[test]
fn notifications_round_trip_and_topic() {
    let all = vec![
        Notification::FileChanged {
            id: None,
            path: "a.md".into(),
            kind: ChangeKind::Modified,
            hash: Some("h".into()),
            origin: Origin::External,
            from: None,
            replaced_by: None,
        },
        Notification::IndexGeneration { n: 3 },
        Notification::JobUpdated(JobStatus {
            job_id: "j".into(),
            status: JobState::Deferred,
            message: None,
            output_paths: vec!["o.md".into()],
            open_path: None,
            hold: None,
        }),
        Notification::ConfigReloaded { errors: vec![] },
        Notification::OpenRequested {
            path: "a.md".into(),
        },
        Notification::ViewsInvalidated {
            view_ids: vec!["v".into()],
        },
    ];
    for n in all {
        let topic = n.topic();
        let v = round_trip(&RpcNotification::new(n));
        assert_eq!(v["method"], serde_json::to_value(topic).expect("topic"));
        assert!(v.get("id").is_none());
    }
}

/// Every marker builds its own variant, whose wire `method` is the marker's `NAME`
/// and is listed in `METHOD_NAMES` (the server's known-method set).
#[test]
fn method_markers_match_the_wire() {
    fn check<M: Method>(p: M::Params, seen: &mut Vec<&'static str>) {
        let req = M::request(p);
        assert_eq!(req.method(), M::NAME);
        let v = round_trip(&RpcRequest::new(RpcId::Num(1), req));
        assert_eq!(v["method"], M::NAME);
        seen.push(M::NAME);
    }
    use methods as m;
    let id = || JobIdParams { job_id: "j".into() };
    let mut seen = Vec::new();
    let s = &mut seen;
    check::<m::Hello>(
        HelloParams {
            protocol_version: 1,
            client: "c".into(),
        },
        s,
    );
    check::<m::Subscribe>(
        SubscribeParams {
            topics: vec![Topic::FileChanged],
        },
        s,
    );
    check::<m::WriteNote>(
        WriteNoteParams {
            id: None,
            path: "a".into(),
            content: "x".into(),
            base_hash: String::new(),
        },
        s,
    );
    check::<m::CreateNote>(
        CreateNoteParams {
            path: "a".into(),
            content: String::new(),
        },
        s,
    );
    check::<m::WriteAttachment>(
        WriteAttachmentParams {
            note_path: "a".into(),
            ext: "png".into(),
            data_base64: String::new(),
        },
        s,
    );
    check::<m::Rename>(
        RenameParams {
            id: None,
            from: "a".into(),
            to: "b".into(),
        },
        s,
    );
    check::<m::Delete>(
        DeleteParams {
            id: None,
            path: "a".into(),
            mode: DeleteMode::Trash,
        },
        s,
    );
    check::<m::DeletePreview>(
        PathParams {
            id: None,
            path: "a".into(),
        },
        s,
    );
    check::<m::DeleteNote>(
        DeleteNoteParams {
            id: None,
            path: "a".into(),
            attachments: vec![],
            mode: DeleteMode::Trash,
        },
        s,
    );
    check::<m::ActionsList>((), s);
    check::<m::RunAction>(
        RunActionParams {
            action_id: "x".into(),
            params: serde_json::Map::new(),
            context: ActionContext::default(),
        },
        s,
    );
    check::<m::Job>(id(), s);
    check::<m::Cancel>(id(), s);
    check::<m::JobsList>(JobsListParams::default(), s);
    check::<m::JobRetry>(id(), s);
    check::<m::JobsStats>(JobsStatsParams::default(), s);
    check::<m::JobTimeline>(id(), s);
    check::<m::IntakeList>(
        IntakeListParams {
            omit_note_ids: false,
            source_kind: None,
            source_key: None,
            day: None,
            outcome: None,
            limit: None,
            offset: None,
        },
        s,
    );
    check::<m::Uri>(UriParams { url: "u".into() }, s);
    check::<m::Status>((), s);
    check::<m::ViewsList>((), s);
    check::<m::ViewRun>(
        ViewRunParams {
            view_id: "v".into(),
            this_path: None,
            sort: Some(ViewSort {
                property: "p".into(),
                direction: ViewSortDir::Desc,
            }),
            select: Some(ViewSelect {
                property: "file.serial".into(),
                value: "Saga".into(),
            }),
        },
        s,
    );
    check::<m::LookupCurrencies>((), s);
    check::<m::LookupGeocode>(LookupGeocodeParams { query: "q".into() }, s);
    check::<m::LookupModels>(
        LookupModelsParams {
            provider: "p".into(),
        },
        s,
    );
    check::<m::LookupChannels>(LookupChannelsParams { ids: vec![] }, s);
    check::<m::Search>(
        SearchParams {
            query: "q".into(),
            limit: 1,
        },
        s,
    );
    check::<m::TrackerItemSetStatus>(
        TrackerItemSetStatusParams {
            source_kind: "k".into(),
            source_key: "s".into(),
            item_id: "i".into(),
            status: None,
        },
        s,
    );
    check::<m::NoteSetBool>(
        NoteSetBoolParams {
            id: None,
            path: "a".into(),
            key: "k".into(),
            value: true,
        },
        s,
    );
    check::<m::MemoryReport>(MemoryReport::default(), s);
    check::<m::ReconcileIntake>(
        ReconcileIntakeParams {
            dry_run: true,
            sources_only: true,
        },
        s,
    );
    check::<m::RestoreStripped>(RestoreStrippedParams { dry_run: true }, s);
    check::<m::TrackerSeed>(
        TrackerSeedParams {
            before: "2026-12-19T20:40:23-06:00".into(),
            apply: true,
        },
        s,
    );
    check::<m::TrackerBackfill>(
        TrackerBackfillParams {
            source: "https://example.com/feed".into(),
            apply: true,
        },
        s,
    );
    check::<m::IntakeRetry>(IntakeRetryParams { id: NoteId(7) }, s);
    check::<m::NoteStages>(NoteStagesParams { id: NoteId(7) }, s);
    check::<m::BindNote>(
        BindNoteParams {
            path: "a.md".into(),
        },
        s,
    );
    check::<m::LocateNote>(LocateNoteParams { id: NoteId(1) }, s);
    check::<m::ImageDescription>(
        ImageDescriptionParams {
            path: "a.png".into(),
        },
        s,
    );
    check::<m::ProposeSource>(ProposeSourceParams { id: NoteId(1) }, s);
    check::<m::ResolveRemovals>(
        ResolveRemovalsParams {
            id: NoteId(1),
            base_hash: "h".into(),
            op: RemovalOp::All {
                verdict: RemovalVerdict::Delete,
            },
        },
        s,
    );
    check::<m::NextFoldNote>(NextFoldNoteParams::default(), s);
    check::<m::VaultApply>(
        VaultApplyParams {
            commit: "a".repeat(40),
        },
        s,
    );
    check::<m::NoteStagesByPath>(
        NoteStagesByPathParams {
            path: "a.md".into(),
        },
        s,
    );
    check::<m::ImageNarrative>(
        ImageNarrativeParams {
            md5s: vec!["0".repeat(32)],
        },
        s,
    );
    check::<m::DeliverRemovalLabels>(DeliverRemovalLabelsParams { labels: vec![] }, s);
    check::<m::DeliverMail>(
        DeliverMailParams {
            data_base64: String::new(),
        },
        s,
    );
    check::<m::LearnedHosts>((), s);
    assert_eq!(seen, METHOD_NAMES);
    // Unit methods carry no `params` key, exactly as the enum always serialised them.
    let v =
        serde_json::to_value(RpcRequest::new(RpcId::Num(2), m::Status::request(()))).expect("v");
    assert_eq!(v, json!({"jsonrpc":"2.0","id":2,"method":"status"}));
}

/// The four results that were ad-hoc `json!` keep their wire shape.
#[test]
fn retyped_results_keep_their_wire_shape() {
    let r = RenameResult {
        from: None,
        rewritten: vec!["a.md".into()],
        skipped_conflicts: vec![],
    };
    assert_eq!(
        round_trip(&r),
        json!({"rewritten": ["a.md"], "skipped_conflicts": []})
    );
    assert_eq!(round_trip(&DeleteResult { path: None }), json!({}));
    let t = SubscribeResult {
        topics: vec![Topic::JobUpdated],
    };
    assert_eq!(round_trip(&t), json!({"topics": ["job_updated"]}));
    assert_eq!(serde_json::to_value(()).expect("unit"), Value::Null);
    assert_eq!(
        (error_codes::REFUSED, error_codes::UNAVAILABLE),
        (1005, 1006)
    );
}

/// Plan round-13 WP-4: `select` round-trips, and its absence keeps the old wire bytes.
#[test]
fn view_run_select_is_optional_and_additive() {
    let old = json!({"view_id": "works#Entries", "this_path": "core/Works.md"});
    let p: ViewRunParams = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(p.select, None);
    assert_eq!(serde_json::to_value(&p).unwrap(), old);
    let with = ViewRunParams {
        select: Some(ViewSelect {
            property: "file.serial".into(),
            value: "Saga".into(),
        }),
        ..p
    };
    let v = round_trip(&with);
    assert_eq!(
        v["select"],
        json!({"property": "file.serial", "value": "Saga"})
    );
}

#[test]
fn trash_enums_keep_their_ledger_and_wire_strings() {
    let loc = [
        (TrashLocation::Vault, "vault"),
        (TrashLocation::System, "system"),
    ];
    for (v, s) in loc {
        assert_eq!(v.as_str(), s);
        assert_eq!(TrashLocation::parse(s), Some(v));
        assert_eq!(serde_json::to_string(&v).unwrap(), format!("\"{s}\""));
        assert_eq!(
            serde_json::from_str::<TrashLocation>(&format!("\"{s}\"")).unwrap(),
            v
        );
    }
    assert_eq!(TrashLocation::default(), TrashLocation::Vault);
    let reasons = [
        (TrashReason::Deleted, "deleted"),
        (TrashReason::Replaced, "replaced"),
        (TrashReason::NoteAttachment, "note-attachment"),
        (TrashReason::Orphan, "orphan"),
        (TrashReason::Seeded, "seeded"),
    ];
    assert_eq!(TrashReason::ALL.len(), reasons.len());
    for (v, s) in reasons {
        assert_eq!(v.as_str(), s);
        assert_eq!(TrashReason::parse(s), Some(v));
        assert_eq!(serde_json::to_string(&v).unwrap(), format!("\"{s}\""));
        assert_eq!(
            serde_json::from_str::<TrashReason>(&format!("\"{s}\"")).unwrap(),
            v
        );
    }
}

#[test]
fn job_timeline_wire_strings() {
    let t = JobTimelineResult {
        job_id: "j".into(),
        job_type: "t".into(),
        status: JobState::Pending,
        created_ms: 1,
        settled_ms: None,
        unavailable: Some(TimelineUnavailable::NotSettled),
        waits: vec![TimelineWait {
            at_ms: 1,
            cause: WaitCause::Breaker,
            blocker: None,
            until_ms: None,
            duration_ms: None,
        }],
        attempts: vec![],
        split: None,
    };
    let v = round_trip(&t);
    assert_eq!(v["status"], "pending");
    assert_eq!(v["unavailable"], "not settled");
    assert_eq!(v["waits"][0]["cause"], "breaker");
    assert!(v.get("available").is_none());
    for (u, s) in [
        (TimelineUnavailable::NotSettled, "not settled"),
        (TimelineUnavailable::PartialCoverage, "partial coverage"),
    ] {
        assert_eq!(serde_json::to_value(u).unwrap(), json!(s));
        assert_eq!(u.to_string(), s);
    }
    assert_eq!(
        WaitCause::parse(WaitCause::Key.as_str()),
        Some(WaitCause::Key)
    );
}

/// Plan note-identity D2: the id rides additively. Old peers' messages (no `id` / `active_id` /
/// result `path` / `from`) parse with the new fields absent, and absent fields are not
/// serialized; present ones are bare integers.
#[test]
fn note_id_fields_are_additive_on_the_wire() {
    let old: WriteNoteParams =
        serde_json::from_value(json!({"path":"a.md","content":"x","base_hash":""})).unwrap();
    assert_eq!(old.id, None);
    assert_eq!(
        round_trip(&old),
        json!({"path":"a.md","content":"x","base_hash":""})
    );
    let new = WriteNoteParams {
        id: Some(NoteId(9)),
        ..old
    };
    assert_eq!(round_trip(&new)["id"], json!(9));
    let r: RenameParams = serde_json::from_value(json!({"from":"a","to":"b"})).unwrap();
    assert_eq!(r.id, None);
    assert_eq!(round_trip(&r), json!({"from":"a","to":"b"}));
    let res: RenameResult =
        serde_json::from_value(json!({"rewritten":[],"skipped_conflicts":[]})).unwrap();
    assert_eq!(
        round_trip(&res),
        json!({"rewritten":[],"skipped_conflicts":[]})
    );
    let w: WriteNoteResult = serde_json::from_value(json!({"written":{"hash":"h"}})).unwrap();
    assert_eq!(
        w,
        WriteNoteResult::Written {
            hash: "h".into(),
            path: None
        }
    );
    assert_eq!(round_trip(&w), json!({"written":{"hash":"h"}}));
    let ctx: ActionContext = serde_json::from_value(json!({"active_path":"a.md"})).unwrap();
    assert_eq!(ctx.active_id, None);
    assert_eq!(round_trip(&ctx), json!({"active_path":"a.md"}));
    let ctx = ActionContext {
        active_id: Some(NoteId(4)),
        ..ctx
    };
    assert_eq!(round_trip(&ctx)["active_id"], json!(4));
    let n: Notification = serde_json::from_value(json!({
        "method":"file_changed",
        "params":{"path":"a.md","kind":"created","origin":"daemon"}
    }))
    .unwrap();
    assert!(matches!(n, Notification::FileChanged { id: None, .. }));
    assert!(round_trip(&n)["params"].get("id").is_none());
}

/// `image_description` wire shapes (plan round-24-quick-wins WP-3).
#[test]
fn image_description_wire_shapes() {
    let req = Request::ImageDescription(ImageDescriptionParams {
        path: "img/a.png".into(),
    });
    assert_eq!(
        round_trip(&req),
        json!({"method":"image_description","params":{"path":"img/a.png"}})
    );
    assert_eq!(
        round_trip(&ImageDescriptionResult {
            narrative: Some("a cat".into())
        }),
        json!({"narrative":"a cat"})
    );
    assert_eq!(
        round_trip(&ImageDescriptionResult { narrative: None }),
        json!({"narrative":null})
    );
}

/// `bind_note` / `locate_note` wire shapes.
#[test]
fn bind_and_locate_note_wire_shapes() {
    let req = Request::BindNote(BindNoteParams {
        path: "a.md".into(),
    });
    assert_eq!(
        round_trip(&req),
        json!({"method":"bind_note","params":{"path":"a.md"}})
    );
    assert_eq!(req.method(), "bind_note");
    assert_eq!(
        round_trip(&BindNoteResult { id: NoteId(3) }),
        json!({"id":3})
    );
    let req = Request::LocateNote(LocateNoteParams { id: NoteId(3) });
    assert_eq!(
        round_trip(&req),
        json!({"method":"locate_note","params":{"id":3}})
    );
    assert!(METHOD_NAMES.contains(&"locate_note") && METHOD_NAMES.contains(&"bind_note"));
    assert_eq!(
        round_trip(&NoteLocation::Live {
            path: "b.md".into()
        }),
        json!({"state":"live","path":"b.md"})
    );
    assert_eq!(
        round_trip(&NoteLocation::Gone {
            replaced_by: Some(NoteId(5))
        }),
        json!({"state":"gone","replaced_by":5})
    );
    assert_eq!(
        round_trip(&NoteLocation::Gone { replaced_by: None }),
        json!({"state":"gone"})
    );
    assert_eq!(
        round_trip(&NoteLocation::Unknown),
        json!({"state":"unknown"})
    );
}

/// D7: the shared constructor's rename pair — destination `Renamed { from }` first, then the
/// source `Deleted` and one `id`; a non-rename is one notification.
#[test]
fn file_changed_builds_the_rename_pair() {
    let got = file_changed(FileChange {
        path: "b.md".into(),
        kind: ChangeKind::Renamed,
        hash: None,
        origin: Origin::External,
        from: Some("a.md".into()),
        replaced_by: None,
        id: Some(NoteId(8)),
    });
    let shape: Vec<_> = got
        .iter()
        .map(|n| match n {
            Notification::FileChanged {
                path,
                kind,
                from,
                id,
                origin,
                ..
            } => (path.as_str(), *kind, from.clone(), *id, *origin),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            (
                "b.md",
                ChangeKind::Renamed,
                Some("a.md".to_owned()),
                Some(NoteId(8)),
                Origin::External
            ),
            (
                "a.md",
                ChangeKind::Deleted,
                None,
                Some(NoteId(8)),
                Origin::External
            ),
        ]
    );
    let one = file_changed(FileChange {
        path: "c.md".into(),
        kind: ChangeKind::Modified,
        hash: Some("h".into()),
        origin: Origin::Daemon,
        from: None,
        replaced_by: None,
        id: Some(NoteId(1)),
    });
    assert_eq!(one.len(), 1);
}

/// Plan tn-review-2026-11-10-remediation D2 (audit F3): the delete / preview / set-bool `id`s and
/// their results' acted-on `path` are additive — absent ones keep the old shape byte for byte.
#[test]
fn by_id_delete_and_set_bool_fields_are_additive() {
    fn same<T: serde::Serialize + serde::de::DeserializeOwned>(v: serde_json::Value) -> T {
        let t: T = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&t).unwrap(), v, "old shape kept");
        t
    }
    let d: DeleteParams = same(json!({"path":"a.md","mode":"trash"}));
    assert_eq!(d.id, None);
    let p: PathParams = same(json!({"path":"a.md"}));
    assert_eq!(p.id, None);
    let n: DeleteNoteParams = same(json!({"path":"a.md","attachments":[],"mode":"trash"}));
    assert_eq!(n.id, None);
    let s: NoteSetBoolParams = same(json!({"path":"a.md","key":"k","value":true}));
    assert_eq!(s.id, None);
    assert_eq!(same::<DeleteResult>(json!({})).path, None);
    assert_eq!(same::<DeletePreviewResult>(json!({"items":[]})).path, None);
    assert_eq!(
        same::<DeleteNoteResult>(json!({"removed":["a.md"],"skipped":[]})).path,
        None
    );
    assert_eq!(same::<NoteSetBoolResult>(json!({"hash":"h"})).path, None);
    // By id: the request carries `id`, the reply the path acted on.
    let d = DeleteParams {
        id: Some(NoteId(3)),
        ..d
    };
    assert_eq!(serde_json::to_value(&d).unwrap()["id"], json!(3));
    let r = DeleteResult {
        path: Some("b.md".into()),
    };
    assert_eq!(serde_json::to_value(&r).unwrap(), json!({"path":"b.md"}));
    let r: NoteSetBoolResult = serde_json::from_value(json!({"hash":"h","path":"b.md"})).unwrap();
    assert_eq!(r.path.as_deref(), Some("b.md"));
}

/// `propose_source` wire shapes (plan sources-publication-model WP-7).
#[test]
fn propose_source_wire_shapes() {
    let req = Request::ProposeSource(ProposeSourceParams { id: NoteId(4) });
    assert_eq!(
        round_trip(&req),
        json!({"method":"propose_source","params":{"id":4}})
    );
    let proposed = ProposeSourceResult::Proposed {
        record: ProposedSource {
            name: "Example".into(),
            kind: Some("blog".into()),
            matchers: SourceMatchers {
                hosts: vec!["example.com".into()],
                prefix: vec!["https://example.com/a/".into()],
                ..SourceMatchers::default()
            },
        },
        notes: vec!["n".into()],
    };
    assert_eq!(
        round_trip(&proposed),
        json!({"match":"proposed","record":{"name":"Example","kind":"blog",
            "hosts":["example.com"],"prefix":["https://example.com/a/"]},"notes":["n"]})
    );
    let existing = ProposeSourceResult::Existing {
        name: "Example".into(),
        missing: SourceMatchers {
            from: vec!["a@example.com".into()],
            ..SourceMatchers::default()
        },
        notes: vec![],
    };
    assert_eq!(
        round_trip(&existing),
        json!({"match":"existing","name":"Example","missing":{"from":["a@example.com"]},"notes":[]})
    );
}

/// Plan intake-removals-sources-rescan WP-4: both removal requests round-trip with their pinned
/// wire shapes; unknown enum strings are refused, never defaulted.
#[test]
fn removal_requests_round_trip() {
    let trim = Request::ResolveRemovals(ResolveRemovalsParams {
        id: NoteId(3),
        base_hash: "abc".into(),
        op: RemovalOp::Trim {
            first: 2,
            last: 4,
            kind: Some(RemovalKind::Cta),
        },
    });
    let v = serde_json::to_value(&trim).expect("v");
    assert_eq!(
        v,
        json!({"method": "resolve_removals", "params": {"id": 3, "base_hash": "abc",
            "op": {"form": "trim", "first": 2, "last": 4, "kind": "cta"}}})
    );
    assert_eq!(serde_json::from_value::<Request>(v).expect("back"), trim);
    let group = json!({"method": "resolve_removals", "params": {"id": 3, "base_hash": "abc",
        "op": {"form": "group", "group": "g1", "verdict": "keep"}}});
    let r: Request = serde_json::from_value(group.clone()).expect("group");
    assert_eq!(serde_json::to_value(&r).expect("v"), group);
    let bad = json!({"method": "resolve_removals", "params": {"id": 3, "base_hash": "abc",
        "op": {"form": "group", "group": "g1", "verdict": "maybe"}}});
    assert!(serde_json::from_value::<Request>(bad).is_err());
    let next = Request::NextFoldNote(NextFoldNoteParams {
        after: Some(NoteId(5)),
    });
    let v = serde_json::to_value(&next).expect("v");
    assert_eq!(
        v,
        json!({"method": "next_fold_note", "params": {"after": 5}})
    );
    assert_eq!(serde_json::from_value::<Request>(v).expect("back"), next);
    let refused = ResolveRemovalsResult::Refused {
        reason: RemovalRefusal::StaleHash,
        current_hash: Some("x".into()),
    };
    assert_eq!(
        round_trip(&refused),
        json!({"outcome": "refused", "reason": "stale_hash", "current_hash": "x"})
    );
    let applied = ResolveRemovalsResult::Applied(RemovalsApplied {
        hash: "h".into(),
        path: "a.md".into(),
        groups: 1,
        media_queued: 2,
        cleanup_job: Some("j1".into()),
        ..RemovalsApplied::default()
    });
    let wire = round_trip(&applied);
    assert_eq!(wire["outcome"], "applied");
    assert_eq!(
        (wire["media_queued"].clone(), wire["cleanup_job"].clone()),
        (json!(2), json!("j1"))
    );
    assert!(wire.get("cleanup_failed").is_none());
    assert_eq!(
        round_trip(&NextFoldNoteResult { path: None }),
        json!({"path": null})
    );
}

/// Plan intake-foundations WP-1: the stage-state wire shape.
#[test]
fn note_stage_states_round_trip() {
    let v = NoteStageStates {
        id: Some(NoteId(7)),
        kind: IntakeKind::Mail,
        stages: vec![
            NoteStage {
                stage: Stage::Enrich,
                state: State::Unfinished,
            },
            NoteStage {
                stage: Stage::Finalize,
                state: State::Skipped {
                    reason: "no tracker row".into(),
                },
            },
            NoteStage {
                stage: Stage::Index,
                state: State::Failed { attempts: 2 },
            },
        ],
    };
    assert_eq!(
        round_trip(&v),
        json!({"id": 7, "kind": "mail", "stages": [
            {"stage": "enrich", "state": "unfinished"},
            {"stage": "finalize", "state": "skipped", "reason": "no tracker row"},
            {"stage": "index", "state": "failed", "attempts": 2},
        ]})
    );
}

/// Plan intake-stage-jobs WP-5: the note retry request and its result on the wire.
#[test]
fn intake_retry_round_trips() {
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(3),
        Request::IntakeRetry(IntakeRetryParams { id: NoteId(7) }),
    ));
    assert_eq!(v["method"], "intake_retry");
    assert_eq!(
        v["params"],
        json!({"id": 7}),
        "id-addressed since protocol 2"
    );
    let r = IntakeRetryResult {
        cleared: 2,
        job_id: "j1".into(),
        status: JobState::Done,
        message: None,
        admitted: 1,
    };
    let v = round_trip(&r);
    assert_eq!(
        v,
        json!({"cleared": 2, "job_id": "j1", "status": "done", "admitted": 1})
    );
    let old: IntakeRetryResult =
        serde_json::from_value(json!({"cleared": 0, "job_id": "j", "status": "pending"})).unwrap();
    assert_eq!(old.admitted, 0);
}

/// Plan intake-stage-jobs WP-7: `exhausted` on the wire, the `note_stages` request and result,
/// and the additive status / intake-list fields (an old-shape result still decodes).
#[test]
fn note_stages_and_additive_status_fields_round_trip() {
    assert_eq!(
        round_trip(&NoteStage {
            stage: Stage::Enrich,
            state: State::Exhausted { attempts: 3 },
        }),
        json!({"stage": "enrich", "state": "exhausted", "attempts": 3})
    );
    let v = round_trip(&RpcRequest::new(
        RpcId::Num(4),
        Request::NoteStages(NoteStagesParams { id: NoteId(7) }),
    ));
    assert_eq!(v["method"], "note_stages");
    assert_eq!(
        v["params"],
        json!({"id": 7}),
        "id-addressed since protocol 2"
    );
    let r = NoteStagesResult {
        states: NoteStageStates {
            id: Some(NoteId(9)),
            kind: IntakeKind::Blog,
            stages: vec![
                NoteStage {
                    stage: Stage::Enrich,
                    state: State::Pending,
                },
                NoteStage {
                    stage: Stage::ImageDescribe,
                    state: State::Failed { attempts: 1 },
                },
                NoteStage {
                    stage: Stage::Index,
                    state: State::Pending,
                },
            ],
        },
        activity: vec![
            StageActivity {
                stage: Stage::Enrich,
                now: StageNow::WaitingService {
                    service: "llm".into(),
                },
            },
            StageActivity {
                stage: Stage::ImageDescribe,
                now: StageNow::WaitingKey {
                    blocker: "action:stage-enrich".into(),
                },
            },
            StageActivity {
                stage: Stage::Index,
                now: StageNow::Idle,
            },
        ],
    };
    assert_eq!(
        round_trip(&r)["activity"],
        json!([
            {"stage": "enrich", "now": "waiting_service", "service": "llm"},
            {"stage": "image_describe", "now": "waiting_key", "blocker": "action:stage-enrich"},
            {"stage": "index", "now": "idle"},
        ])
    );
    // An unknown stage name is refused on decode (WP-R1: the stage is typed).
    assert!(
        serde_json::from_value::<NoteStage>(json!({"stage": "images", "state": "done"})).is_err()
    );
    let old: StatusResult = serde_json::from_value(json!({"generation": 3})).unwrap();
    assert_eq!(old.intake, None);
    assert_eq!(old.automation, None);
    for (mode, wire) in [(Automation::On, "on"), (Automation::Off, "off")] {
        let mut s = old.clone();
        s.automation = Some(mode);
        assert_eq!(round_trip(&s)["automation"], json!(wire));
    }
    let mut s = old.clone();
    s.intake = Some(IntakeStatus {
        window_days: 14,
        pending: 1,
        ..IntakeStatus::default()
    });
    assert_eq!(
        round_trip(&s)["intake"],
        json!({"window_days": 14, "pending": 1, "failed": 0, "exhausted": 0, "age_secs": 0})
    );
    let item: IntakeItem = serde_json::from_value(json!({
        "source_kind": "blog", "source_key": "k", "item_id": "i", "title": "t", "url": "u",
        "first_seen_ms": 1, "day": "2026-11-28", "outcome": "note"
    }))
    .unwrap();
    assert_eq!(
        (item.note_path, item.status, item.stages),
        (None, None, None)
    );
    // WP-R2 (B8): a linked item carries the typed stage states, not a rendered summary.
    let item: IntakeItem = serde_json::from_value(json!({
        "source_kind": "blog", "source_key": "k", "item_id": "i", "title": "t", "url": "u",
        "first_seen_ms": 1, "day": "2026-11-28", "outcome": "note",
        "stages": {"id": 3, "kind": "blog", "stages": [
            {"stage": "enrich", "state": "failed", "attempts": 2}
        ]}
    }))
    .unwrap();
    let st = item.stages.expect("typed stages");
    assert_eq!((st.id, st.kind), (Some(NoteId(3)), IntakeKind::Blog));
    assert_eq!(st.stages[0].state, State::Failed { attempts: 2 });
}

/// `vault_apply` wire shapes: every answer is one flat object with a `state`.
#[test]
fn vault_apply_wire_shapes() {
    let id = "0123456789abcdef0123456789abcdef01234567";
    let req = Request::VaultApply(VaultApplyParams { commit: id.into() });
    assert_eq!(
        round_trip(&req),
        json!({"method":"vault_apply","params":{"commit":id}})
    );
    assert_eq!(req.method(), "vault_apply");
    let applied = VaultApplyResult::Applied {
        commit: id.into(),
        files: 3,
        moves: 2,
        copies: 1,
    };
    let later = VaultApplyResult::Later;
    let refused = |reason| VaultApplyResult::Refused { reason };
    for (result, wire) in [
        (
            applied,
            json!({"state":"applied","commit":id,"files":3,"moves":2,"copies":1}),
        ),
        (
            VaultApplyResult::AlreadyThere,
            json!({"state":"already_there"}),
        ),
        (
            later(VaultApplyLater::Busy),
            json!({"state":"later","reason":"busy"}),
        ),
        (
            later(VaultApplyLater::Uncommitted(4)),
            json!({"state":"later","reason":"uncommitted","count":4}),
        ),
        (
            later(VaultApplyLater::Held(5)),
            json!({"state":"later","reason":"held","count":5}),
        ),
        (
            later(VaultApplyLater::HeadMoved),
            json!({"state":"later","reason":"head_moved"}),
        ),
        (
            later(VaultApplyLater::NotDescendant),
            json!({"state":"later","reason":"not_descendant"}),
        ),
        (
            refused(VaultApplyRefused::NotOnMaster),
            json!({"state":"refused","reason":"not_on_master"}),
        ),
        (
            refused(VaultApplyRefused::InProgress),
            json!({"state":"refused","reason":"in_progress"}),
        ),
        (
            refused(VaultApplyRefused::Unmerged),
            json!({"state":"refused","reason":"unmerged"}),
        ),
    ] {
        assert_eq!(round_trip(&result), wire);
    }
}

/// The requests a replica sends its hub (plan multi-host-replica WP-7).
#[test]
fn hub_request_wire_shapes() {
    let label = DeliveredRemovalLabel {
        key: "0".repeat(32),
        path: Some("a.md".into()),
        publication: "P".into(),
        kind: "cta".into(),
        verdict: RemovalVerdict::Delete,
        origin: RemovalOrigin::Fold,
        line: "a line".into(),
        at_ms: 5,
    };
    let v = round_trip(&Request::DeliverRemovalLabels(DeliverRemovalLabelsParams {
        labels: vec![label.clone()],
    }));
    let mut wire = json!({"key": "0".repeat(32), "path": "a.md", "publication": "P", "kind": "cta",
        "verdict": "delete", "origin": "fold", "line": "a line", "at_ms": 5});
    assert_eq!(
        v,
        json!({"method": "deliver_removal_labels", "params": {"labels": [wire.clone()]}})
    );
    wire.as_object_mut().unwrap().remove("path");
    assert_eq!(
        round_trip(&DeliveredRemovalLabel {
            path: None,
            ..label
        }),
        wire
    );
    wire["note_id"] = json!(7);
    assert!(
        serde_json::from_value::<DeliveredRemovalLabel>(wire).is_err(),
        "a note id is refused, not dropped"
    );
    assert_eq!(
        round_trip(&DeliverRemovalLabelsResult {
            stored: 2,
            known: 1
        }),
        json!({"stored": 2, "known": 1})
    );
    assert_eq!(
        round_trip(&Request::DeliverMail(DeliverMailParams {
            data_base64: "eA==".into()
        })),
        json!({"method": "deliver_mail", "params": {"data_base64": "eA=="}})
    );
    assert_eq!(
        round_trip(&DeliverMailResult { stored: false }),
        json!({"stored": false})
    );
    assert!(
        serde_json::from_value::<DeliverMailParams>(json!({"data_base64": "", "name": "a.eml"}))
            .is_err(),
        "no file name crosses"
    );
    assert_eq!(
        round_trip(&NoteStagesByPathResult::NotIntake),
        json!({"state": "not_intake"})
    );
    assert_eq!(
        round_trip(&NoteStagesByPathResult::NoNote),
        json!({"state": "no_note"})
    );
    assert_eq!(
        round_trip(&LearnedHostsResult {
            hosts: vec![LearnedHost {
                host: "h.example".into(),
                publication: "P".into(),
                first_ms: 3,
                evidence: "rss-link".into(),
            }],
        }),
        json!({"hosts": [{"host": "h.example", "publication": "P", "first_ms": 3, "evidence": "rss-link"}]})
    );
}

/// The fields WP-7 of plan multi-host-replica added are absent by default, so an older peer reads
/// and writes the same bytes as before.
#[test]
fn hub_fields_are_additive() {
    let old = json!({"generation": 1, "queue": {}, "config_errors": [], "services": []});
    let mut s: StatusResult = serde_json::from_value(old).unwrap();
    assert_eq!(s.hub, None);
    assert_eq!(round_trip(&s).get("hub"), None);
    s.hub = Some(HubStatus {
        reachable: true,
        reason: None,
        last_contact_ms: Some(9),
        verdicts_waiting: 0,
        mail_waiting: None,
    });
    assert_eq!(
        round_trip(&s)["hub"],
        json!({"reachable": true, "last_contact_ms": 9, "verdicts_waiting": 0})
    );
    s.hub = Some(HubStatus {
        reachable: false,
        reason: Some("r".into()),
        last_contact_ms: None,
        verdicts_waiting: 3,
        mail_waiting: Some(0),
    });
    assert_eq!(
        round_trip(&s)["hub"],
        json!({"reachable": false, "reason": "r", "verdicts_waiting": 3, "mail_waiting": 0})
    );

    let old = json!({"hits": [], "semantic": false});
    let mut r: SearchResult = serde_json::from_value(old.clone()).unwrap();
    assert!(!r.offline);
    assert_eq!(round_trip(&r), old);
    r.offline = true;
    assert_eq!(
        round_trip(&r),
        json!({"hits": [], "semantic": false, "offline": true})
    );

    let mut p: IntakeListParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(round_trip(&p), json!({}));
    p.omit_note_ids = true;
    assert_eq!(round_trip(&p), json!({"omit_note_ids": true}));
}
