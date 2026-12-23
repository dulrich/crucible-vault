//! Plan intake-stage-jobs WP-7: the intake stage chip of the focused note — what an unfinished
//! intake note's stages are doing (running, waiting for a service, failed with a retry, or
//! quietly pending), read from the daemon's `note_stages` off the UI thread.
//!
//! Requests: one `note_stages` per change of the focused note (open, tab switch, pane focus),
//! one after a retry, and a bounded refresh every [`REFRESH_EVERY`] only while the chip is
//! showing. A finished, not-purchased (all skipped) or non-intake note shows nothing and costs
//! the one request per focus; `NOT_FOUND` / an older daemon's `METHOD_NOT_FOUND` (any failed
//! read) means "no chip", never a user-facing error.

use cv_protocol::{NoteId, NoteStagesResult, Stage, StageNow, State};
use iced::Task;
use iced::widget::{button, container, row, text};
use iced::{Element, Length};

use super::App;
use crate::message::{IntakeChipMsg, Message};
use crate::theme::Tokens;

/// The chip's refresh interval while it is showing (nothing ticks otherwise).
pub const REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// What the chip shows, one state at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChipState {
    /// A stage's job is running.
    Running(Stage),
    /// A stage waits for `service`.
    Waiting { stage: Stage, service: String },
    /// A stage failed (or exhausted its attempts): offers retry.
    Failed(Stage),
    /// Some stage is still pending / queued (the quiet form).
    Pending(Stage),
}

impl ChipState {
    /// The chip's text (stage and service names from the wire, never a path).
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Running(s) => format!("{s}: running"),
            Self::Waiting { stage, service } => format!("{stage}: waiting for {service}"),
            Self::Failed(s) => format!("failed: {s}"),
            Self::Pending(s) => format!("pending: {s}"),
        }
    }
}

/// The chip of a `note_stages` answer, by precedence running > waiting for a service >
/// failed/exhausted > pending; `None` for a finished note (every stage done or skipped, which
/// includes a not-purchased note).
#[must_use]
pub fn chip_state(r: &NoteStagesResult) -> Option<ChipState> {
    let unsettled = |s: &State| !s.is_settled();
    let first_unsettled = r.states.stages.iter().find(|s| unsettled(&s.state))?;
    if let Some(a) = r.activity.iter().find(|a| a.now == StageNow::Running) {
        return Some(ChipState::Running(a.stage));
    }
    if let Some((stage, service)) = r.activity.iter().find_map(|a| match &a.now {
        StageNow::WaitingService { service } => Some((a.stage, service.clone())),
        _ => None,
    }) {
        return Some(ChipState::Waiting { stage, service });
    }
    if let Some(s) = r
        .states
        .stages
        .iter()
        .find(|s| matches!(s.state, State::Failed { .. } | State::Exhausted { .. }))
    {
        return Some(ChipState::Failed(s.stage));
    }
    // Pending, unfinished, stuck, queued, waiting on a key or merely idle (the AutoFile stage
    // reads idle while its `file-as-kind` job runs): the quiet pending form, never a failure.
    Some(ChipState::Pending(first_unsettled.stage))
}

/// The chip's state: the focused note it follows and the last answer for it.
#[derive(Debug, Default)]
pub struct IntakeChip {
    /// The focused note's id the chip follows (`None`: no note focused, or an unbound tab), so
    /// a rename keeps the chip on its note (plan tn-review-2026-11-28-remediation WP-R2).
    pub id: Option<NoteId>,
    /// The last `note_stages` answer for `id` (`None`: not intake, unknown or not yet read).
    pub stages: Option<NoteStagesResult>,
    /// What is in flight (a read, a retry, both, or a read owed after a retry).
    pub flight: Flight,
}

/// The chip's requests in flight, one state at a time (plan tn-review-2026-11-28-remediation
/// WP-R11 D6: replaces two booleans, one combination of which dropped a refresh).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Flight {
    /// Nothing in flight.
    #[default]
    Idle,
    /// A `note_stages` read is out.
    Reading,
    /// A retry is out.
    Retrying,
    /// A read and a retry are both out.
    ReadingAndRetrying,
    /// A read is out and a retry was answered meanwhile: the read predates the retry's effect,
    /// so another read follows it.
    ReadingThenRefresh,
}

impl Flight {
    /// A retry is out.
    #[must_use]
    pub fn retrying(self) -> bool {
        matches!(self, Self::Retrying | Self::ReadingAndRetrying)
    }

    /// A read is out.
    #[must_use]
    pub fn reading(self) -> bool {
        matches!(
            self,
            Self::Reading | Self::ReadingAndRetrying | Self::ReadingThenRefresh
        )
    }
}

impl IntakeChip {
    /// What the chip shows now (`None`: no chip).
    #[must_use]
    pub fn state(&self) -> Option<ChipState> {
        self.stages.as_ref().and_then(chip_state)
    }
}

impl App {
    /// The update post-pass: when the focused note changed, follow it and read its stages.
    pub(super) fn intake_chip_follow(&mut self) -> Task<Message> {
        let now = self.active_note().and_then(|t| t.note);
        if now == self.intake_chip.id {
            return Task::none();
        }
        self.intake_chip = IntakeChip {
            id: now,
            ..IntakeChip::default()
        };
        self.intake_chip_fetch()
    }

    /// Reads the followed note's stages off the UI thread (nothing without a daemon).
    fn intake_chip_fetch(&mut self) -> Task<Message> {
        let Some(id) = self.intake_chip.id else {
            return Task::none();
        };
        if self.daemon.is_none() || self.intake_chip.flight.reading() {
            return Task::none();
        }
        self.intake_chip.flight = match self.intake_chip.flight {
            Flight::Retrying => Flight::ReadingAndRetrying,
            _ => Flight::Reading,
        };
        self.rpc(
            move |d| d.note_stages(id).map_err(|e| e.to_string()),
            move |result| Message::IntakeChip(IntakeChipMsg::Loaded { id, result }),
        )
    }

    pub(super) fn update_intake_chip(&mut self, m: IntakeChipMsg) -> Task<Message> {
        match m {
            IntakeChipMsg::Loaded { id, result } => {
                if self.intake_chip.id != Some(id) {
                    return Task::none();
                }
                let flight = self.intake_chip.flight;
                self.intake_chip.flight = match flight {
                    Flight::ReadingAndRetrying => Flight::Retrying,
                    _ => Flight::Idle,
                };
                self.intake_chip.stages = match result {
                    Ok(r) => Some(r),
                    Err(e) => {
                        tracing::debug!(error = %e, "note_stages: no chip");
                        None
                    }
                };
                if flight == Flight::ReadingThenRefresh {
                    return self.intake_chip_fetch();
                }
                Task::none()
            }
            IntakeChipMsg::Tick => {
                if self.intake_chip.state().is_some() && !self.intake_chip.flight.retrying() {
                    return self.intake_chip_fetch();
                }
                Task::none()
            }
            IntakeChipMsg::Retry => {
                let Some(id) = self.intake_chip.id else {
                    return Task::none();
                };
                // A replica runs no intake stage.
                if self.host.is_replica()
                    || self.intake_chip.flight.retrying()
                    || self.daemon.is_none()
                {
                    return Task::none();
                }
                self.intake_chip.flight = match self.intake_chip.flight {
                    Flight::Reading | Flight::ReadingThenRefresh => Flight::ReadingAndRetrying,
                    _ => Flight::Retrying,
                };
                self.rpc(
                    move |d| d.intake_retry(id).map_err(|e| e.to_string()),
                    move |result| Message::IntakeChip(IntakeChipMsg::Retried { id, result }),
                )
            }
            IntakeChipMsg::Retried { id, result } => {
                if self.intake_chip.id != Some(id) {
                    return Task::none();
                }
                self.intake_chip.flight = match self.intake_chip.flight {
                    Flight::ReadingAndRetrying => Flight::ReadingThenRefresh,
                    _ => Flight::Idle,
                };
                match result {
                    Err(e) => self.status.set_error(format!("Retry failed: {e}")),
                    Ok(r) if r.status == cv_protocol::JobState::Failed => {
                        let msg = r.message.unwrap_or_else(|| "the retry job failed".into());
                        self.status.set_error(format!("Retry failed: {msg}"));
                    }
                    Ok(_) => {}
                }
                self.intake_chip_fetch()
            }
        }
    }

    /// The chip's tick: only while the chip is showing.
    pub(super) fn intake_chip_subscription(&self) -> iced::Subscription<Message> {
        if self.intake_chip.state().is_some() {
            iced::time::every(REFRESH_EVERY).map(|_| Message::IntakeChip(IntakeChipMsg::Tick))
        } else {
            iced::Subscription::none()
        }
    }

    /// Whether the chip in `state` has a Retry button: a failed stage, not on a replica.
    pub(super) fn offers_retry(&self, state: &ChipState) -> bool {
        matches!(state, ChipState::Failed(_)) && !self.host.is_replica()
    }

    /// The chip for the focused pane (`None`: no chip).
    pub(super) fn intake_chip_view<'a>(&self, t: Tokens) -> Option<Element<'a, Message>> {
        let state = self.intake_chip.state()?;
        let col = match state {
            ChipState::Failed(_) => t.error_text,
            ChipState::Pending(_) => t.text_faint,
            _ => t.text_dim,
        };
        let mut bar = row![text(state.label()).size(12).color(col.to_color())]
            .spacing(8)
            .align_y(iced::Alignment::Center);
        if self.offers_retry(&state) {
            let retry = if self.intake_chip.flight.retrying() {
                button(text("Retrying…").size(12))
            } else {
                button(text("Retry").size(12)).on_press(Message::IntakeChip(IntakeChipMsg::Retry))
            };
            bar = bar.push(retry);
        }
        Some(
            container(
                container(bar)
                    .padding([2, 8])
                    .style(move |_| container::Style {
                        background: Some(t.panel_2.to_color().into()),
                        border: iced::Border {
                            color: col.to_color(),
                            width: 1.0,
                            radius: 6.0.into(),
                        },
                        ..container::Style::default()
                    }),
            )
            .width(Length::Fill)
            .into(),
        )
    }
}
