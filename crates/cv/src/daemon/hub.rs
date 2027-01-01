//! A replica's use of its hub (plan multi-host-replica WP-7): which requests go there ([`route`]),
//! the link that says whether they can ([`Shared::hub_link`]), and the answers without it.
//!
//! A request is forwarded only while the link is up; while it is down the offline answer comes at
//! once. The link is up only after the peer answered a `status` request with `role: hub`, which
//! rules out a replica, this daemon itself, and a hung hub that still accepts connections.

use std::collections::VecDeque;

use cv_protocol::{
    HubStatus, ImageDescriptionParams, ImageDescriptionResult, ImageNarrativeParams,
    IntakeListParams, LearnedHostsResult, NoteStagesByPathParams, NoteStagesByPathResult,
    NoteStagesParams, NoteStagesResult, Role, SearchParams, SearchResult, SubscribeParams,
    SubscribeResult, Topic, TrackerItemSetStatusParams, ViewResult, ViewRunParams, methods,
};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::queue::not_intake;
use super::*;
use crate::hub_client::{self, Conn, HubError, HubTimes, Incoming};

/// Who answers a request on a replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// This daemon.
    Local,
    /// The hub, wholly or in part.
    Hub,
    /// Nobody; the subject of the refusal ([`crate::steps::hub_only_reason`]).
    Refused(&'static str),
}

/// The route of `req` on a replica. Without a wildcard: a new request has to be placed here.
pub(super) fn route(req: &Request, tracker_view: impl Fn(&str) -> bool) -> Route {
    match req {
        Request::ViewRun(p) if tracker_view(&p.view_id) => Route::Hub,
        Request::IntakeList(_)
        | Request::NoteStages(_)
        | Request::ImageDescription(_)
        | Request::Search(_)
        | Request::TrackerItemSetStatus(_)
        | Request::Status
        | Request::LearnedHosts => Route::Hub,
        Request::Hello(_)
        | Request::Subscribe(_)
        | Request::WriteNote(_)
        | Request::CreateNote(_)
        | Request::WriteAttachment(_)
        | Request::Rename(_)
        | Request::Delete(_)
        | Request::DeletePreview(_)
        | Request::DeleteNote(_)
        | Request::ActionsList
        | Request::RunAction(_)
        | Request::Job(_)
        | Request::Cancel(_)
        | Request::JobsList(_)
        | Request::JobRetry(_)
        | Request::JobsStats(_)
        | Request::JobTimeline(_)
        | Request::Uri(_)
        | Request::ViewsList
        | Request::ViewRun(_)
        | Request::LookupCurrencies
        | Request::LookupGeocode(_)
        | Request::LookupModels(_)
        | Request::LookupChannels(_)
        | Request::NoteSetBool(_)
        | Request::MemoryReport(_)
        | Request::BindNote(_)
        | Request::LocateNote(_)
        | Request::ProposeSource(_)
        | Request::ResolveRemovals(_)
        | Request::NextFoldNote(_)
        | Request::VaultApply(_) => Route::Local,
        Request::ReconcileIntake(_) | Request::RestoreStripped(_) => {
            Route::Refused("action \"intake-reconcile\"")
        }
        Request::TrackerSeed(_) => Route::Refused("action \"tracker-seed\""),
        Request::TrackerBackfill(_) => Route::Refused("action \"track-blogs\""),
        Request::IntakeRetry(_) => Route::Refused("intake retry"),
        Request::NoteStagesByPath(_) => Route::Refused("request \"note_stages_by_path\""),
        Request::ImageNarrative(_) => Route::Refused("request \"image_narrative\""),
        Request::DeliverRemovalLabels(_) => Route::Refused("request \"deliver_removal_labels\""),
        Request::DeliverMail(_) => Route::Refused("request \"deliver_mail\""),
    }
}

/// The link as last seen.
struct Link {
    up: bool,
    /// Why it is down.
    reason: String,
    /// Counts the times it came up, so that a late failure of a call does not end a newer link.
    epoch: u64,
    /// Whether the log has a line for the present state.
    logged: bool,
    last_contact_ms: Option<i64>,
}

/// A replica's hub.
pub(super) struct Hub {
    socket: Option<PathBuf>,
    pub(super) times: HubTimes,
    /// What the mail passes know about the files; it outlives every connection.
    pub(super) mail: Arc<Mutex<forward_mail::Memory>>,
    link: Mutex<Link>,
    views: Mutex<ViewCache>,
    /// A failed call took the link down: the link task drops its connection.
    dropped: Notify,
    /// A new verdict waits.
    verdict: Notify,
}

impl Hub {
    pub(super) fn new(socket: Option<PathBuf>, times: HubTimes) -> Self {
        let reason = match &socket {
            Some(_) => "not connected yet",
            None => "CV_HUB_SOCKET is not set",
        };
        Self {
            socket,
            times,
            mail: Arc::default(),
            link: Mutex::new(Link {
                up: false,
                reason: reason.to_owned(),
                epoch: 0,
                logged: false,
                last_contact_ms: None,
            }),
            views: Mutex::default(),
            dropped: Notify::new(),
            verdict: Notify::new(),
        }
    }

    fn contact(&self) {
        lock(&self.link).last_contact_ms = Some(now_ms());
    }

    fn is_up(&self, epoch: u64) -> bool {
        let link = lock(&self.link);
        link.up && link.epoch == epoch
    }

    /// The socket and the epoch while the link is up, else why it is down.
    fn up(&self) -> Result<(&Path, u64), HubError> {
        let link = lock(&self.link);
        match &self.socket {
            Some(s) if link.up => Ok((s, link.epoch)),
            _ => Err(HubError::unreachable(link.reason.clone())),
        }
    }
}

/// The most view results kept for the time without a hub.
const MAX_VIEWS: usize = 64;
/// The most bytes they may take together, keys included.
const MAX_VIEW_BYTES: usize = 8 * 1024 * 1024;

/// The hub's last result of each view run (every parameter counts), least recently used first.
#[derive(Default)]
struct ViewCache {
    entries: VecDeque<CachedView>,
    bytes: usize,
}

struct CachedView {
    key: String,
    json: String,
    at_ms: i64,
}

impl CachedView {
    fn bytes(&self) -> usize {
        self.key.len() + self.json.len()
    }
}

impl ViewCache {
    fn take(&mut self, key: &str) -> Option<CachedView> {
        let at = self.entries.iter().position(|e| e.key == key)?;
        let e = self.entries.remove(at)?;
        self.bytes -= e.bytes();
        Some(e)
    }

    /// Keeps `json`, dropping the least recently used results over the bounds; a result larger
    /// than all of them may be is not kept.
    fn put(&mut self, key: String, json: String, at_ms: i64) {
        self.take(&key);
        let e = CachedView { key, json, at_ms };
        if e.bytes() > MAX_VIEW_BYTES {
            return;
        }
        self.bytes += e.bytes();
        self.entries.push_back(e);
        while self.entries.len() > MAX_VIEWS || self.bytes > MAX_VIEW_BYTES {
            let Some(old) = self.entries.pop_front() else {
                return;
            };
            self.bytes -= old.bytes();
        }
    }

    /// The kept result for `key`, marked stale.
    fn stale(&mut self, key: &str) -> Option<Value> {
        let e = self.take(key)?;
        let mut v: Value = serde_json::from_str(&e.json).ok()?;
        v.as_object_mut()?
            .insert("stale_since_ms".into(), e.at_ms.into());
        self.bytes += e.bytes();
        self.entries.push_back(e);
        Some(v)
    }
}

/// The answer to a request that needed the hub: the hub's own error, else `UNAVAILABLE`.
fn offline(e: HubError) -> RpcError {
    match e {
        HubError::Rpc(e) => e,
        e => rpc_err(
            error_codes::UNAVAILABLE,
            format!("the hub is not reachable: {}", e.reason()),
        ),
    }
}

impl Shared {
    pub(super) fn hub(&self) -> Result<&Hub, HubError> {
        self.hub
            .as_ref()
            .ok_or_else(|| HubError::unreachable("this daemon is not a replica"))
    }

    /// One request to the hub, only while the link is up. A failure to reach it takes the link
    /// down, except a search that ran out of time: the hub may be waiting for its embedder.
    async fn hub_call<M: Method>(&self, params: M::Params) -> Result<M::Result, HubError> {
        let hub = self.hub()?;
        let (socket, epoch) = hub.up()?;
        let r = hub_client::call::<M>(socket, params, hub.times.call).await;
        match &r {
            Err(HubError::Unreachable {
                timed_out: true, ..
            }) if M::NAME == methods::Search::NAME => {}
            Err(HubError::Unreachable { reason, .. }) => self.hub_down(epoch, reason),
            _ => hub.contact(),
        }
        r
    }

    /// [`Self::hub_call`] for the delivery of verdicts, on the link `epoch`; its caller judges a
    /// failure.
    pub(super) async fn deliver_call<M: Method>(
        &self,
        epoch: u64,
        params: M::Params,
    ) -> Result<M::Result, HubError> {
        let bound = self.hub()?.times.deliver;
        self.call_on::<M>(epoch, params, bound).await
    }

    /// One request on the link `epoch` within `bound`; its caller judges a failure.
    pub(super) async fn call_on<M: Method>(
        &self,
        epoch: u64,
        params: M::Params,
        bound: std::time::Duration,
    ) -> Result<M::Result, HubError> {
        let hub = self.hub()?;
        let (socket, now) = hub.up()?;
        if now != epoch {
            return Err(HubError::unreachable("the link was renewed"));
        }
        let r = hub_client::call::<M>(socket, params, bound).await;
        if !matches!(r, Err(HubError::Unreachable { .. })) {
            hub.contact();
        }
        r
    }

    /// A verdict was stored: the link task delivers it.
    pub(super) fn wake_delivery(&self) {
        if let Some(hub) = &self.hub {
            hub.verdict.notify_one();
        }
    }

    pub(super) async fn delivery_woken(&self) {
        match &self.hub {
            Some(hub) => hub.verdict.notified().await,
            None => std::future::pending().await,
        }
    }

    /// The views the hub evaluates have to be run again: they turned stale or fresh.
    fn invalidate_hub_views(&self) {
        let view_ids = self.views.tracker_view_ids();
        if !view_ids.is_empty() {
            self.publish(Notification::ViewsInvalidated { view_ids });
        }
    }

    fn hub_up(&self, hub: &Hub) -> u64 {
        let epoch = {
            let mut link = lock(&hub.link);
            link.up = true;
            link.reason.clear();
            link.epoch += 1;
            link.logged = true;
            link.last_contact_ms = Some(now_ms());
            link.epoch
        };
        tracing::info!("hub: reachable");
        self.invalidate_hub_views();
        epoch
    }

    /// Takes the link `epoch` down; nothing when it is down already or a newer one is up.
    pub(super) fn hub_down(&self, epoch: u64, reason: &str) {
        let Some(hub) = &self.hub else { return };
        {
            let mut link = lock(&hub.link);
            if !link.up || link.epoch != epoch {
                return;
            }
            link.up = false;
            link.reason = reason.to_owned();
        }
        tracing::info!(%reason, "hub: unreachable");
        hub.dropped.notify_one();
        self.invalidate_hub_views();
    }

    /// A try to bring the link up failed: the reason is kept, and logged the first time only.
    fn hub_still_down(hub: &Hub, reason: String) {
        let first = {
            let mut link = lock(&hub.link);
            link.reason.clone_from(&reason);
            !std::mem::replace(&mut link.logged, true)
        };
        if first {
            tracing::info!(%reason, "hub: unreachable");
        }
    }

    /// The link task of a replica: up, down, and up again, until `stop`.
    pub(super) async fn hub_link(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let Some(hub) = &self.hub else { return };
        let Some(socket) = &hub.socket else {
            tracing::info!("hub: unreachable: CV_HUB_SOCKET is not set");
            return;
        };
        let work = async {
            loop {
                let bound = hub.times.connect;
                match tokio::time::timeout(bound, connect(socket)).await {
                    Ok(Ok(conn)) => {
                        let epoch = self.hub_up(hub);
                        let e = tokio::select! {
                            e = self.hub_session(hub, epoch, conn) => e,
                            never = self.deliver_while_up(epoch) => match never {},
                            never = self.forward_mail_while_up(epoch) => match never {},
                        };
                        self.hub_down(epoch, &e.reason());
                    }
                    Ok(Err(e)) => Self::hub_still_down(hub, e.reason()),
                    Err(_) => {
                        Self::hub_still_down(hub, hub_client::no_answer(bound, true).reason());
                    }
                }
                tokio::time::sleep(hub.times.retry).await;
            }
        };
        tokio::select! {
            _ = stop.changed() => {}
            () = work => {}
        }
    }

    /// Serves the link `epoch` until it ends; returns why.
    async fn hub_session(&self, hub: &Hub, epoch: u64, mut conn: Conn) -> HubError {
        let mut due = Instant::now() + hub.times.ping_every;
        let mut awaited = None;
        loop {
            tokio::select! {
                () = hub.dropped.notified() => {
                    // A permit left from an earlier link says nothing about this one.
                    if !hub.is_up(epoch) {
                        return HubError::unreachable("a request failed");
                    }
                }
                line = conn.next() => match line {
                    Err(e) => return e,
                    Ok(Incoming::Reply(id, Ok(_))) if awaited == Some(id) => {
                        awaited = None;
                        due = Instant::now() + hub.times.ping_every;
                        hub.contact();
                    }
                    Ok(Incoming::Event(Notification::ViewsInvalidated { mut view_ids })) => {
                        view_ids.retain(|id| self.views.is_tracker_view(id));
                        if !view_ids.is_empty() {
                            self.publish(Notification::ViewsInvalidated { view_ids });
                        }
                    }
                    Ok(_) => {}
                },
                () = tokio::time::sleep_until(due) => {
                    let bound = hub.times.ping;
                    if awaited.is_some() {
                        return hub_client::no_answer(bound, true);
                    }
                    // The deadline covers the write and the wait for the answer.
                    due = Instant::now() + bound;
                    match tokio::time::timeout_at(due, conn.send(vec![hub_client::hello()])).await {
                        Ok(Ok(id)) => awaited = Some(id),
                        Ok(Err(e)) => return e,
                        Err(_) => return hub_client::no_answer(bound, true),
                    }
                }
            }
        }
    }

    /// The `hub` part of `status`.
    fn hub_status(&self, hub: &Hub) -> Result<HubStatus, RpcError> {
        let verdicts_waiting = lock(&self.state)
            .waiting_removal_label_count()
            .map_err(rpc_from_state)?;
        let link = lock(&hub.link);
        Ok(HubStatus {
            reachable: link.up,
            reason: (!link.up).then(|| link.reason.clone()),
            last_contact_ms: link.last_contact_ms,
            verdicts_waiting,
            mail_waiting: None,
        })
    }

    /// `status` with this daemon's memory snapshot, and on a replica the hub's counts.
    pub(super) async fn status_reply(&self) -> Result<StatusResult, RpcError> {
        let mut s = self.status()?;
        if let Some(hub) = &self.hub {
            if let Ok(theirs) = self.hub_call::<methods::Status>(()).await {
                s.tracker_items = theirs.tracker_items;
                s.link_records = theirs.link_records;
                s.intake = theirs.intake;
            }
            let mut link = self.hub_status(hub)?;
            link.mail_waiting = self.mail_waiting().await;
            s.hub = Some(link);
        }
        s.memory = Some(Box::new(self.memory_status().await));
        Ok(s)
    }

    /// Answers a request of [`Route::Hub`].
    pub(super) async fn handle_by_hub(&self, req: Request) -> Result<String, RpcError> {
        use cv_protocol::methods as m;
        match req {
            Request::Status => reply::<m::Status>(self.status_reply().await),
            Request::ViewRun(p) => reply::<m::ViewRun>(self.hub_view(p).await),
            Request::IntakeList(p) => reply::<m::IntakeList>(self.hub_intake_list(p).await),
            Request::NoteStages(p) => reply::<m::NoteStages>(self.hub_note_stages(p).await),
            Request::ImageDescription(p) => {
                reply::<m::ImageDescription>(self.hub_image_description(p).await)
            }
            Request::Search(p) => reply::<m::Search>(self.hub_search(p).await),
            Request::TrackerItemSetStatus(p) => {
                reply::<m::TrackerItemSetStatus>(self.hub_set_tracker_status(p).await)
            }
            Request::LearnedHosts => {
                let r: Result<LearnedHostsResult, _> = self.hub_call::<m::LearnedHosts>(()).await;
                reply::<m::LearnedHosts>(r.map_err(offline))
            }
            other => Err(internal(format!("no hub route for {}", other.method()))),
        }
    }

    /// The hub's result, or without the hub its last one for the same parameters, marked stale.
    async fn hub_view(&self, p: ViewRunParams) -> Result<ViewResult, RpcError> {
        let key = serde_json::to_string(&p).map_err(internal)?;
        match self.hub_call::<methods::ViewRun>(p).await {
            Ok(v) => {
                if let Some(hub) = &self.hub {
                    let json = serde_json::to_string(&v).map_err(internal)?;
                    lock(&hub.views).put(key, json, now_ms());
                }
                Ok(v)
            }
            Err(HubError::Rpc(e)) => Err(e),
            Err(e) => {
                let kept = self
                    .hub
                    .as_ref()
                    .and_then(|hub| lock(&hub.views).stale(&key));
                kept.map(ViewResult).ok_or_else(|| offline(e))
            }
        }
    }

    /// The hub's rows. Their stages carry no id of the hub, but this host's for the same path.
    async fn hub_intake_list(&self, mut p: IntakeListParams) -> Result<IntakeListResult, RpcError> {
        p.omit_note_ids = true;
        let mut r = self
            .hub_call::<methods::IntakeList>(p)
            .await
            .map_err(offline)?;
        let state = lock(&self.state);
        for item in &mut r.items {
            if let Some(s) = &mut item.stages {
                s.id = match &item.note_path {
                    Some(path) => state.note_id_at(path).map_err(rpc_from_state)?,
                    None => None,
                };
            }
        }
        Ok(r)
    }

    async fn hub_note_stages(&self, p: NoteStagesParams) -> Result<NoteStagesResult, RpcError> {
        let path = self.live_path(p.id)?;
        let params = NoteStagesByPathParams { path: path.clone() };
        match self
            .hub_call::<methods::NoteStagesByPath>(params)
            .await
            .map_err(offline)?
        {
            NoteStagesByPathResult::Stages { mut stages } => {
                stages.states.id = Some(p.id);
                Ok(stages)
            }
            NoteStagesByPathResult::NotIntake => Err(not_intake(&path)),
            NoteStagesByPathResult::NoNote => {
                Err(rpc_err(error_codes::NOT_FOUND, "not synced to the hub yet"))
            }
        }
    }

    async fn hub_image_description(
        &self,
        p: ImageDescriptionParams,
    ) -> Result<ImageDescriptionResult, RpcError> {
        let md5s = self.image_keys(p).await?;
        if md5s.is_empty() {
            return Ok(ImageDescriptionResult::default());
        }
        self.hub_call::<methods::ImageNarrative>(ImageNarrativeParams { md5s })
            .await
            .map_err(offline)
    }

    /// The hub's hits, or without the hub those of the local full-text index.
    async fn hub_search(&self, p: SearchParams) -> Result<SearchResult, RpcError> {
        match self.hub_call::<methods::Search>(p.clone()).await {
            Err(HubError::Rpc(e)) => Err(e),
            Ok(r) => Ok(r),
            Err(_) => crate::search_query::search_offline(self.config.index_db.clone(), p)
                .await
                .map_err(internal),
        }
    }

    async fn hub_set_tracker_status(&self, p: TrackerItemSetStatusParams) -> Result<(), RpcError> {
        self.hub_call::<methods::TrackerItemSetStatus>(p)
            .await
            .map_err(|e| match e {
                HubError::Unreachable {
                    reason, sent: true, ..
                } => rpc_err(
                    error_codes::UNAVAILABLE,
                    format!(
                        "the hub is not reachable: {reason}; the change is not confirmed and may have been made"
                    ),
                ),
                e => offline(e),
            })
    }
}

/// A connection over which the hub has shown that it is one, subscribed to its view changes.
async fn connect(socket: &Path) -> Result<Conn, HubError> {
    let mut conn = Conn::open(socket).await?;
    let subscribe = Request::Subscribe(SubscribeParams {
        topics: vec![Topic::ViewsInvalidated],
    });
    let id = conn
        .send(vec![hub_client::hello(), subscribe, Request::Status])
        .await?;
    conn.answer::<HelloResult>(id).await?;
    conn.answer::<SubscribeResult>(id + 1).await?;
    let status: StatusResult = conn.answer(id + 2).await?;
    if status.role != Some(Role::Hub) {
        return Err(HubError::unreachable(
            "the daemon behind CV_HUB_SOCKET is not a hub",
        ));
    }
    Ok(conn)
}

#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;
