//! Plan intake-stage-jobs WP-7: the intake stage chip of the focused note, over `FakeDaemon`.

use cv_protocol::{
    IntakeRetryResult, JobState, NoteStage, NoteStageStates, NoteStagesResult, StageActivity,
    StageNow, StageStateWire,
};

use super::support::{notice, setup};
use crate::app::intake_chip::ChipState;
use crate::daemon::{DaemonClient, FakeDaemon};
use crate::message::{ExplorerMsg, IntakeChipMsg, Message};

const NOTE: &str = "chip/n.md";
const OTHER: &str = "chip/o.md";

fn result(stages: &[(&str, StageStateWire)], activity: &[(&str, StageNow)]) -> NoteStagesResult {
    NoteStagesResult {
        states: NoteStageStates {
            id: None,
            kind: "blog".into(),
            stages: stages
                .iter()
                .map(|(s, st)| NoteStage {
                    stage: (*s).into(),
                    state: st.clone(),
                })
                .collect(),
        },
        activity: activity
            .iter()
            .map(|(s, now)| StageActivity {
                stage: (*s).into(),
                now: now.clone(),
            })
            .collect(),
    }
}

/// Opens [`NOTE`] with `reply` scripted and returns the chip state.
fn chip_for(reply: Option<NoteStagesResult>) -> Option<ChipState> {
    let (_tmp, d, mut app) = setup(&[]);
    create(&d, &[NOTE]);
    d.set_stages_reply(NOTE, reply).expect("script");
    let _ = app.send(Message::Explorer(ExplorerMsg::Open(NOTE.into())));
    assert_eq!(
        d.stages_calls().expect("calls"),
        [NOTE],
        "one read per focus"
    );
    app.intake_chip.state()
}

fn create(d: &FakeDaemon, paths: &[&str]) {
    for p in paths {
        d.create_note(p, "body").expect("create");
    }
}

fn failed(n: u32) -> StageStateWire {
    StageStateWire::Failed { attempts: n }
}

#[test]
fn a_running_stage_outranks_waiting_and_failed() {
    let r = result(
        &[
            ("enrich", StageStateWire::Pending),
            ("images", failed(1)),
            ("index", StageStateWire::Pending),
        ],
        &[
            (
                "enrich",
                StageNow::WaitingService {
                    service: "ollama".into(),
                },
            ),
            ("index", StageNow::Running),
        ],
    );
    let s = chip_for(Some(r)).expect("chip");
    assert_eq!(s, ChipState::Running("index".into()));
    assert_eq!(s.label(), "index: running");
}

#[test]
fn waiting_for_a_service_outranks_failed() {
    let r = result(
        &[("enrich", StageStateWire::Pending), ("images", failed(2))],
        &[(
            "enrich",
            StageNow::WaitingService {
                service: "ollama".into(),
            },
        )],
    );
    let s = chip_for(Some(r)).expect("chip");
    assert_eq!(s.label(), "enrich: waiting for ollama");
}

#[test]
fn failed_and_exhausted_stages_offer_retry() {
    for st in [failed(1), StageStateWire::Exhausted { attempts: 3 }] {
        let r = result(
            &[("enrich", StageStateWire::Done), ("images", st)],
            &[("index", StageNow::Queued)],
        );
        let s = chip_for(Some(r)).expect("chip");
        assert_eq!(s, ChipState::Failed("images".into()));
        assert_eq!(s.label(), "failed: images");
    }
}

#[test]
fn finished_not_purchased_and_non_intake_notes_show_no_chip() {
    let done = result(
        &[
            ("enrich", StageStateWire::Done),
            ("file", StageStateWire::Skipped { reason: "x".into() }),
        ],
        &[],
    );
    assert_eq!(chip_for(Some(done)), None);
    let skipped = |s: &'static str| {
        (
            s,
            StageStateWire::Skipped {
                reason: "not purchased".into(),
            },
        )
    };
    let unbought = result(&[skipped("enrich"), skipped("index")], &[]);
    assert_eq!(chip_for(Some(unbought)), None);
    assert_eq!(chip_for(None), None, "NOT_FOUND: no chip");
}

#[test]
fn an_idle_pending_stage_shows_the_pending_form() {
    let r = result(
        &[
            ("enrich", StageStateWire::Done),
            ("file", StageStateWire::Pending),
        ],
        &[("file", StageNow::Idle)],
    );
    let s = chip_for(Some(r)).expect("chip");
    assert_eq!(s, ChipState::Pending("file".into()));
    assert_eq!(s.label(), "pending: file");
}

#[test]
fn retry_calls_intake_retry_then_reads_the_stages_again() {
    let (_tmp, d, mut app) = setup(&[]);
    create(&d, &[NOTE, OTHER]);
    d.set_stages_reply(NOTE, Some(result(&[("images", failed(1))], &[])))
        .expect("script");
    let _ = app.send(Message::Explorer(ExplorerMsg::Open(OTHER.into())));
    let _ = app.send(Message::Explorer(ExplorerMsg::Open(NOTE.into())));
    assert_eq!(
        app.intake_chip.state(),
        Some(ChipState::Failed("images".into()))
    );
    // The daemon's answer after the retry: the stage is running again.
    d.set_stages_reply(
        NOTE,
        Some(result(
            &[("images", StageStateWire::Pending)],
            &[("images", StageNow::Running)],
        )),
    )
    .expect("script");
    let _ = app.update(Message::IntakeChip(IntakeChipMsg::Retry));
    assert!(app.intake_chip.retrying, "retry shows it is in flight");
    app.pump();
    assert!(!app.intake_chip.retrying);
    assert_eq!(d.retry_calls().expect("calls"), [NOTE]);
    assert_eq!(d.stages_calls().expect("calls"), [OTHER, NOTE, NOTE]);
    assert_eq!(
        app.intake_chip.state(),
        Some(ChipState::Running("images".into()))
    );
    // The refresh tick reads again only while the chip shows.
    let _ = app.send(Message::IntakeChip(IntakeChipMsg::Tick));
    assert_eq!(d.stages_calls().expect("calls").len(), 4);
    d.set_stages_reply(NOTE, None).expect("script");
    let _ = app.send(Message::IntakeChip(IntakeChipMsg::Tick));
    let _ = app.send(Message::IntakeChip(IntakeChipMsg::Tick));
    assert_eq!(
        d.stages_calls().expect("calls").len(),
        5,
        "no chip: no tick read"
    );
}

#[test]
fn a_failed_retry_surfaces_its_message() {
    let (_tmp, d, mut app) = setup(&[]);
    create(&d, &[NOTE]);
    d.set_stages_reply(NOTE, Some(result(&[("images", failed(1))], &[])))
        .expect("script");
    d.set_retry_reply(Some(IntakeRetryResult {
        cleared: 1,
        job_id: "j".into(),
        status: JobState::Failed,
        message: Some("tracker locked".into()),
        admitted: 0,
    }))
    .expect("script");
    let _ = app.send(Message::Explorer(ExplorerMsg::Open(NOTE.into())));
    let _ = app.send(Message::IntakeChip(IntakeChipMsg::Retry));
    assert_eq!(notice(&app), Some("Retry failed: tracker locked"));
    assert_eq!(
        d.stages_calls().expect("calls").len(),
        2,
        "re-read after retry"
    );
}
