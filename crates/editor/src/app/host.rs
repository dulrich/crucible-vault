//! Plan multi-host-replica WP-8: what kind of host the daemon is. The role, last sync and hub of
//! the last `status` answer and the conflict copies of the local index, read off the UI thread
//! once per connection; on a replica also when tracker views are invalidated and every
//! [`REFRESH_EVERY`]. On a hub, or with a daemon that sends no role, nothing shows.

use chrono::TimeZone;
use cv_protocol::{HubStatus, Role, SyncResult, SyncStatus};
use iced::Task;

use super::{App, TabKind};
use crate::daemon::DaemonClient;
use crate::message::{HostMsg, Message};

/// The refresh interval on a replica (nothing ticks otherwise).
pub const REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The frontmatter key that marks a conflict copy.
const CONFLICT_KEY: &str = "conflict-of";

/// One fetch's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct HostAnswer {
    pub role: Option<Role>,
    pub sync: Option<SyncStatus>,
    pub hub: Option<HubStatus>,
    /// The conflict copies by path (`None`: the index could not be read).
    pub copies: Option<Vec<String>>,
}

/// The last answer and the fetch in flight.
#[derive(Debug, Default)]
pub struct HostState {
    pub role: Option<Role>,
    pub sync: Option<SyncStatus>,
    pub hub: Option<HubStatus>,
    pub copies: Vec<String>,
    /// A `status` call of this connection has been answered.
    pub(super) answered: bool,
    /// A fetch of this connection is out.
    pub in_flight: bool,
    /// Another fetch was asked for while one was out.
    pub(super) owed: bool,
}

impl HostState {
    #[must_use]
    pub fn is_replica(&self) -> bool {
        self.role == Some(Role::Replica)
    }
}

/// One part of the status item; `warn` draws it in the warn colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub warn: bool,
}

/// How long before `now_s` the second `then_s` was.
#[must_use]
pub fn ago(then_s: u64, now_s: u64) -> String {
    let secs = now_s.saturating_sub(then_s);
    match secs {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..172_800 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

/// The last sync in one phrase.
#[must_use]
pub fn sync_text(sync: Option<&SyncStatus>, now_s: u64) -> String {
    let (result, last_success) = match sync {
        None => return "not synced yet".to_owned(),
        Some(SyncStatus::Unreadable { .. }) => return "sync state unreadable".to_owned(),
        Some(SyncStatus::Read {
            result,
            last_success,
            ..
        }) => (*result, *last_success),
    };
    let word = match result {
        SyncResult::Ok => {
            return last_success.map_or_else(
                || "never synced".to_owned(),
                |s| format!("synced {}", ago(s, now_s)),
            );
        }
        SyncResult::Waiting => "waiting",
        SyncResult::Busy => "busy",
        SyncResult::Later => "postponed",
        SyncResult::Unreachable => "unreachable",
        SyncResult::Failed => "failed",
    };
    match last_success {
        Some(s) => format!("sync {word}, last success {}", ago(s, now_s)),
        None => format!("sync {word}, never succeeded"),
    }
}

/// The status item's parts at `now_s` (seconds since the epoch); empty unless a replica.
#[must_use]
pub fn status_segments(h: &HostState, now_s: u64) -> Vec<Segment> {
    if !h.is_replica() {
        return Vec::new();
    }
    let plain = |text: String| Segment { text, warn: false };
    let mut out = vec![
        plain("replica".to_owned()),
        plain(sync_text(h.sync.as_ref(), now_s)),
    ];
    if let Some(hub) = &h.hub {
        out.push(Segment {
            text: if hub.reachable {
                "hub reachable"
            } else {
                "hub unreachable"
            }
            .to_owned(),
            warn: !hub.reachable,
        });
    }
    match h.copies.len() {
        0 => {}
        1 => out.push(plain("1 conflict copy".to_owned())),
        n => out.push(plain(format!("{n} conflict copies"))),
    }
    out
}

/// `ms` since the epoch as a date and time in `tz` (`None`: out of range).
#[must_use]
pub fn date_time<Tz: TimeZone>(ms: i64, tz: &Tz) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let at = tz.timestamp_millis_opt(ms).single()?;
    Some(at.format("%Y-%m-%d %H:%M").to_string())
}

/// The line above a repeated view result.
#[must_use]
pub fn stale_line<Tz: TimeZone>(ms: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let at = date_time(ms, tz).unwrap_or_else(|| "an unknown time".to_owned());
    format!("hub not reachable: as of {at}")
}

/// The rows Settings → Status adds on a replica, as `(label, value)`.
#[must_use]
pub fn status_rows<Tz: TimeZone>(h: &HostState, now_s: u64, tz: &Tz) -> Vec<(&'static str, String)>
where
    Tz::Offset: std::fmt::Display,
{
    if !h.is_replica() {
        return Vec::new();
    }
    let (hub, waiting) = match &h.hub {
        None => ("unknown".to_owned(), "unknown".to_owned()),
        Some(s) => {
            let hub = if s.reachable {
                "reachable".to_owned()
            } else {
                let reason = s.reason.as_deref().unwrap_or("no reason given");
                let contact = s
                    .last_contact_ms
                    .and_then(|ms| date_time(ms, tz))
                    .map_or_else(
                        || "no contact yet".to_owned(),
                        |at| format!("last contact {at}"),
                    );
                format!("unreachable: {reason} ({contact})")
            };
            (hub, s.verdicts_waiting.to_string())
        }
    };
    vec![
        ("Role", "replica".to_owned()),
        ("Last sync", sync_text(h.sync.as_ref(), now_s)),
        ("Hub", hub),
        ("Verdicts waiting", waiting),
    ]
}

/// Seconds since the epoch.
#[must_use]
pub fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The blocking read behind one fetch.
fn read(d: &dyn DaemonClient) -> Result<HostAnswer, String> {
    let s = d.status().map_err(|e| e.to_string())?;
    let copies = d
        .index()
        .with_query(|q| q.md_paths_with_prop_key(CONFLICT_KEY))
        .map_err(|e| tracing::warn!(error = %e, "conflict copies unreadable"))
        .ok();
    Ok(HostAnswer {
        role: s.role,
        sync: s.sync,
        hub: s.hub,
        copies,
    })
}

impl App {
    /// Reads the host state off the UI thread; with one already out, another follows it.
    pub(super) fn fetch_host(&mut self) -> Task<Message> {
        if self.daemon.is_none() {
            return Task::none();
        }
        if self.host.in_flight {
            self.host.owed = true;
            return Task::none();
        }
        self.host.in_flight = true;
        let epoch = self.connection_epoch();
        self.rpc(read, move |result| {
            Message::Host(HostMsg::Loaded { epoch, result })
        })
    }

    /// The first fetch of a new connection: whatever was out belongs to the old one.
    pub(super) fn fetch_host_anew(&mut self) -> Task<Message> {
        self.host.in_flight = false;
        self.host.owed = false;
        self.host.answered = false;
        self.fetch_host()
    }

    /// Tracker views were invalidated: on a replica the hub link may have changed.
    pub(super) fn host_invalidated(&mut self) -> Task<Message> {
        // Without an answer yet (still out, or failed) the role of this daemon is unknown.
        if self.host.is_replica() || !self.host.answered {
            return self.fetch_host();
        }
        Task::none()
    }

    pub(super) fn update_host(&mut self, m: HostMsg) -> Task<Message> {
        match m {
            HostMsg::Loaded { epoch, result } => {
                if epoch != self.connection_epoch() {
                    return Task::none();
                }
                self.host.in_flight = false;
                let owed = std::mem::take(&mut self.host.owed);
                match result {
                    Ok(a) => {
                        self.host.answered = true;
                        self.host.role = a.role;
                        self.host.sync = a.sync;
                        self.host.hub = a.hub;
                        if let Some(c) = a.copies {
                            self.host.copies = c;
                        }
                    }
                    Err(e) => tracing::debug!(error = %e, "host status unread"),
                }
                let again = if owed && (self.host.is_replica() || !self.host.answered) {
                    self.fetch_host()
                } else {
                    Task::none()
                };
                if !self.host.is_replica() {
                    return again;
                }
                // A replica needs the action list to know what is hub-only.
                let actions = self.fetch_actions();
                return Task::batch([actions, again]);
            }
            HostMsg::Tick => {
                if self.host.is_replica() && !self.host.in_flight {
                    return self.fetch_host();
                }
            }
            HostMsg::OpenStatus => {
                self.open_singleton(TabKind::Settings, self.focus);
                return self.update_settings(crate::settings::SettingsMsg::Section(
                    crate::settings::Section::Status,
                ));
            }
            HostMsg::Open(path) => self.open(&path),
        }
        Task::none()
    }

    /// The refresh tick: on a replica only.
    pub(super) fn host_subscription(&self) -> iced::Subscription<Message> {
        if self.host.is_replica() {
            iced::time::every(REFRESH_EVERY).map(|_| Message::Host(HostMsg::Tick))
        } else {
            iced::Subscription::none()
        }
    }
}
