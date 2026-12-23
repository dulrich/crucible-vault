//! The Status page: the daemon's existing `status` RPC (generation, queue counts, config
//! errors, service health), read-only. Refreshed when the page opens and on every
//! `ConfigReloaded`; the RPC runs off the UI thread like every daemon call. Config errors the
//! settings router could not attribute to a file page are listed here too.

use cv_protocol::StatusResult;
use iced::widget::{button, column, row, text};
use iced::{Element, Length};

use super::SettingsMsg;
use crate::app::host::{HostState, now_s, status_rows};
use crate::message::{HostMsg, Message};
use crate::theme::Tokens;

/// The most conflict copies listed.
pub const COPY_ROWS: usize = 200;

/// The line under a cut list of `n` conflict copies.
#[must_use]
pub fn left_out(n: usize) -> Option<String> {
    n.checked_sub(COPY_ROWS)
        .filter(|m| *m > 0)
        .map(|m| format!("{m} more not listed"))
}

/// The Status page model.
#[derive(Debug, Default)]
pub struct StatusPage {
    /// The last `status` result (`None` = not fetched yet).
    pub result: Option<StatusResult>,
    /// The last fetch error.
    pub error: Option<String>,
    /// A fetch is in flight.
    pub loading: bool,
    /// `ConfigReloaded` errors naming no known file.
    pub unrouted: Vec<String>,
}

impl StatusPage {
    /// Lands a `status` result.
    pub fn loaded(&mut self, r: Result<StatusResult, String>) {
        self.loading = false;
        match r {
            Ok(s) => {
                self.result = Some(s);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }
}

fn kv<'a>(k: &'a str, v: String, t: Tokens) -> Element<'a, Message> {
    row![
        text(k)
            .size(14)
            .color(t.text_dim.to_color())
            .width(Length::Fixed(200.0)),
        text(v).size(14),
    ]
    .spacing(6)
    .into()
}

/// The page.
pub fn view<'a>(s: &'a StatusPage, host: &'a HostState, t: Tokens) -> Element<'a, Message> {
    let refresh = button(crate::theme::control_label(
        if s.loading {
            "Refreshing…"
        } else {
            "Refresh"
        },
        14.0,
    ))
    .height(crate::theme::CONTROL)
    .padding([0, 14])
    .style(crate::theme::icon_button_style(t, false))
    .on_press_maybe((!s.loading).then_some(Message::Settings(SettingsMsg::RefreshStatus)));
    let mut col = column![refresh].spacing(8);
    if let Some(e) = &s.error {
        col = col.push(
            text(format!("status failed: {e}"))
                .size(13)
                .color(t.error_text.to_color()),
        );
    }
    match &s.result {
        Some(r) => {
            col = col.push(kv("Index generation", r.generation.to_string(), t));
            let queue = if r.queue.is_empty() {
                "empty".to_owned()
            } else {
                r.queue
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect::<Vec<_>>()
                    .join(" · ")
            };
            col = col.push(kv("Queue", queue, t));
            let services = if r.services.is_empty() {
                "none reported".to_owned()
            } else {
                r.services
                    .iter()
                    .map(|h| format!("{}: {}", h.service, h.state))
                    .collect::<Vec<_>>()
                    .join(" · ")
            };
            col = col.push(kv("Services", services, t));
            col = col.push(kv("Config errors", r.config_errors.len().to_string(), t));
            for e in &r.config_errors {
                col = col.push(text(e.as_str()).size(13).color(t.warn_text.to_color()));
            }
        }
        None if s.loading => {
            col = col.push(text("loading…").size(13).color(t.text_faint.to_color()));
        }
        None => {}
    }
    for (k, v) in status_rows(host, now_s(), &chrono::Local) {
        col = col.push(kv(k, v, t));
    }
    if !host.copies.is_empty() {
        col = col.push(text("Conflict copies").size(14).color(t.heading.to_color()));
        for path in host.copies.iter().take(COPY_ROWS) {
            col = col.push(
                button(text(path.as_str()).size(13))
                    .padding(0)
                    .style(button::text)
                    .on_press(Message::Host(HostMsg::Open(path.clone()))),
            );
        }
        if let Some(more) = left_out(host.copies.len()) {
            col = col.push(text(more).size(13).color(t.text_faint.to_color()));
        }
    }
    if !s.unrouted.is_empty() {
        col = col.push(
            text("Reload errors not tied to a settings page")
                .size(14)
                .color(t.heading.to_color()),
        );
        for e in &s.unrouted {
            col = col.push(text(e.as_str()).size(13).color(t.warn_text.to_color()));
        }
    }
    col.into()
}
