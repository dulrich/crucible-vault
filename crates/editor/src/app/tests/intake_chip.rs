//! Plan intake-stage-jobs WP-7: the intake stage chip of the focused note, over `FakeDaemon`.

use cv_protocol::{
    IntakeKind, IntakeRetryResult, JobState, NoteStage, NoteStageStates, NoteStagesResult, Stage,
    StageActivity, StageNow, State,
};

use super::support::{notice, setup};
use crate::app::RpcExec;
use crate::app::intake_chip::{ChipState, Flight};
use crate::daemon::{DaemonClient, FakeDaemon};
use crate::message::{ExplorerMsg, IntakeChipMsg, Message};

const NOTE: &str = "chip/n.md";
const OTHER: &str = "chip/o.md";

fn result(stages: &[(&str, State)], activity: &[(&str, StageNow)]) -> NoteStagesResult {
    NoteStagesResult {
        states: NoteStageStates {
            id: None,
            kind: IntakeKind::Blog,
            stages: stages
                .iter()
                .map(|(s, st)| NoteStage {
                    stage: Stage::parse(s).expect("a stage"),
                    state: st.clone(),
                })
                .collect(),
        },
        activity: activity
            .iter()
            .map(|(s, now)| StageActivity {
                stage: Stage::parse(s).expect("a stage"),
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

fn failed(n: u32) -> State {
    State::Failed { attempts: n }
}

#[test]
fn a_running_stage_outranks_waiting_and_failed() {
    let r = result(
        &[
            ("enrich", State::Pending),
            ("image_describe", failed(1)),
            ("index", State::Pending),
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
    assert_eq!(s, ChipState::Running(Stage::Index));
    assert_eq!(s.label(), "index: running");
}

#[test]
fn waiting_for_a_service_outranks_failed() {
    let r = result(
        &[("enrich", State::Pending), ("image_describe", failed(2))],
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
    for st in [failed(1), State::Exhausted { attempts: 3 }] {
        let r = result(
            &[("enrich", State::Done), ("image_describe", st)],
            &[("index", StageNow::Queued)],
        );
        let s = chip_for(Some(r)).expect("chip");
        assert_eq!(s, ChipState::Failed(Stage::ImageDescribe));
        assert_eq!(s.label(), "failed: image_describe");
    }
}

#[test]
fn finished_not_purchased_and_non_intake_notes_show_no_chip() {
    let done = result(
        &[
            ("enrich", State::Done),
            ("auto_file", State::Skipped { reason: "x".into() }),
        ],
        &[],
    );
    assert_eq!(chip_for(Some(done)), None);
    let skipped = |s: &'static str| {
        (
            s,
            State::Skipped {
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
        &[("enrich", State::Done), ("auto_file", State::Pending)],
        &[("auto_file", StageNow::Idle)],
    );
    let s = chip_for(Some(r)).expect("chip");
    assert_eq!(s, ChipState::Pending(Stage::AutoFile));
    assert_eq!(s.label(), "pending: auto_file");
}

#[test]
fn retry_calls_intake_retry_then_reads_the_stages_again() {
    let (_tmp, d, mut app) = setup(&[]);
    create(&d, &[NOTE, OTHER]);
    d.set_stages_reply(NOTE, Some(result(&[("image_describe", failed(1))], &[])))
        .expect("script");
    let _ = app.send(Message::Explorer(ExplorerMsg::Open(OTHER.into())));
    let _ = app.send(Message::Explorer(ExplorerMsg::Open(NOTE.into())));
    assert_eq!(
        app.intake_chip.state(),
        Some(ChipState::Failed(Stage::ImageDescribe))
    );
    // The daemon's answer after the retry: the stage is running again.
    d.set_stages_reply(
        NOTE,
        Some(result(
            &[("image_describe", State::Pending)],
            &[("image_describe", StageNow::Running)],
        )),
    )
    .expect("script");
    let _ = app.update(Message::IntakeChip(IntakeChipMsg::Retry));
    assert!(
        app.intake_chip.flight.retrying(),
        "retry shows it is in flight"
    );
    app.pump();
    assert_eq!(app.intake_chip.flight, Flight::Idle);
    assert_eq!(d.retry_calls().expect("calls"), [NOTE]);
    assert_eq!(d.stages_calls().expect("calls"), [OTHER, NOTE, NOTE]);
    assert_eq!(
        app.intake_chip.state(),
        Some(ChipState::Running(Stage::ImageDescribe))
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
    d.set_stages_reply(NOTE, Some(result(&[("image_describe", failed(1))], &[])))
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

#[test]
fn a_retry_answered_while_a_read_is_out_schedules_a_follow_up_read() {
    let (_tmp, d, mut app) = setup(&[]);
    create(&d, &[NOTE]);
    d.set_stages_reply(NOTE, Some(result(&[("image_describe", failed(1))], &[])))
        .expect("script");
    let _ = app.send(Message::Explorer(ExplorerMsg::Open(NOTE.into())));
    assert_eq!(d.stages_calls().expect("calls"), [NOTE]);
    // A tick read and a retry are both out; the retry's answer arrives first.
    let _ = app.update(Message::IntakeChip(IntakeChipMsg::Tick));
    let _ = app.update(Message::IntakeChip(IntakeChipMsg::Retry));
    assert_eq!(app.intake_chip.flight, Flight::ReadingAndRetrying);
    match &mut app.rpc_exec {
        RpcExec::Queue(q) => q.swap(0, 1),
        RpcExec::Pool => panic!("the test app queues its completions"),
    }
    app.pump();
    assert_eq!(
        d.stages_calls().expect("calls"),
        [NOTE, NOTE, NOTE],
        "the read that was out predates the retry, so another follows it"
    );
    assert_eq!(app.intake_chip.flight, Flight::Idle);
}
