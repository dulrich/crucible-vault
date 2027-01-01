//! `cv daemon`: startup, shared state, request dispatch and shutdown.
//!
//! Submodules: [`errors`] (RPC error mapping), [`notes`] (vault/note RPCs), [`apply`]
//! (`vault_apply`), [`queue`] (job/queue/intake/tracker/status RPCs), [`bridge`] (vault events →
//! notifications → views), [`background`] (spool drain, config poller), [`hub`], [`deliver`] and
//! [`forward_mail`] (what a replica reads from and delivers to its hub).
//!
//! Startup order (brief pin 4): config → `StateDb` → `VaultFs` → `VaultWriter::open` → an
//! interrupted vault apply is finished → writer+watcher thread — all on the calling thread, before
//! any tokio runtime exists ([`Daemon::start`]) — then, inside a runtime, bind the socket → send
//! the events of that apply → drain the spool → serve ([`Daemon::spawn`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use cv_protocol::{
    Automation, CreateNoteResult, DeleteMode, DeleteNoteParams, DeleteNoteResult, DeleteParams,
    DeletePreviewItem, DeletePreviewResult, DeleteResult, HelloResult, IntakeListResult, JobStatus,
    JobsListResult, Method, Notification, PROTOCOL_VERSION, PathParams, RenameParams, RenameResult,
    Request, Role, RpcError, StatusResult, UriResult, ViewsListResult, WriteAttachmentParams,
    WriteAttachmentResult, WriteNoteParams, WriteNoteResult, error_codes,
};
use cv_state::{QueueConfig, RetryOutcome, StateDb, StateError, StateReader};
use cv_vault::{
    ContentHash, EventKind, VaultError, VaultEvent, VaultFs, VaultWriter, WatchConfig, WriterHandle,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::config::Config;
use crate::hub_client::HubTimes;
use crate::lookup::{LookupBases, Lookups};
use crate::runner::{ProductionExecutor, Runner, RunnerDeps, StepExecutor, SystemClock};
use crate::sync::{lock, read, write};
use crate::uri::{self, UriAction};
use crate::views::{ViewError, ViewRegistry};
use crate::{now_ms, spool};

mod apply;
mod background;
mod bridge;
mod deliver;
mod errors;
mod forward_mail;
mod hub;
mod images;
mod mail_watch;
mod memory;
mod notes;
mod propose;
mod queue;
mod read_sync;
mod removals;
pub(crate) mod trash;

pub(crate) use background::clear_stale_socket;
use background::{config_poller, drain_spool};
use bridge::{generation_listener, start_event_bridge};
pub use errors::rpc_err;
pub(crate) use errors::{JobError, rpc_from_state, rpc_from_vault, rpc_held};
use errors::{internal, reply, unavailable};
pub(crate) use memory::{ReleaseReason, release_after_burst, running_job};

/// Broadcast capacity for notifications (a lagging subscriber skips, never blocks).
const EVENT_CAPACITY: usize = 1024;

/// Job slots that may claim any job (`RunnerDeps::concurrency`).
pub(crate) const GENERAL_SLOTS: usize = 3;
/// Extra slots that claim only `fast` actions (`RunnerDeps::fast_slots`).
pub(crate) const FAST_SLOTS: usize = 1;

/// Parses a positive-integer thread-count env value; `None` for an invalid or zero value (the
/// caller warns and falls back).
fn parse_threads(v: &str) -> Option<usize> {
    v.trim().parse::<usize>().ok().filter(|n| *n > 0)
}

/// The tokio thread rule (plan round-23 WP-3, `docs/spikes/daemon-threads/FINDINGS.md`):
/// workers = `TOKIO_WORKER_THREADS` or `min(slots, parallelism)` (at least 1); blocking-pool cap =
/// `CV_MAX_BLOCKING_THREADS` or `4 × slots` (at least the worker count). Invalid or zero env
/// values fall back to the default and come back as warnings.
pub(crate) fn runtime_threads(
    slots: usize,
    parallelism: usize,
    env_workers: Option<&str>,
    env_blocking: Option<&str>,
) -> ((usize, usize), Vec<String>) {
    let mut warnings = Vec::new();
    let mut env = |name: &str, v: Option<&str>| {
        let v = v?;
        let parsed = parse_threads(v);
        if parsed.is_none() {
            warnings.push(format!("{name}={v:?} is not a positive integer; ignored"));
        }
        parsed
    };
    let w =
        env("TOKIO_WORKER_THREADS", env_workers).unwrap_or_else(|| slots.min(parallelism).max(1));
    let b = env("CV_MAX_BLOCKING_THREADS", env_blocking)
        .unwrap_or(4 * slots)
        .max(w);
    ((w, b), warnings)
}

/// Builds the daemon's tokio runtime with the [`runtime_threads`] caps, logging the choice once.
pub(crate) fn build_runtime() -> Result<tokio::runtime::Runtime> {
    let parallelism = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let ((w, b), warnings) = runtime_threads(
        GENERAL_SLOTS + FAST_SLOTS,
        parallelism,
        std::env::var("TOKIO_WORKER_THREADS").ok().as_deref(),
        std::env::var("CV_MAX_BLOCKING_THREADS").ok().as_deref(),
    );
    for m in &warnings {
        tracing::warn!("{m}");
    }
    tracing::info!(
        worker_threads = w,
        max_blocking_threads = b,
        "tokio runtime"
    );
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(w)
        .max_blocking_threads(b)
        .build()
        .context("building the tokio runtime")
}
/// How long a start waits for another process's git lock to finish an interrupted vault apply.
const APPLY_LOCK_WAIT: Duration = Duration::from_secs(10);
/// Upper bound on the ` N` collision suffix search.
const MAX_SUFFIX: u32 = 10_000;
/// `write_attachment` decoded-size cap (25 MiB).
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;

fn too_large() -> RpcError {
    rpc_err(
        error_codes::INVALID_PARAMS,
        format!("attachment exceeds {MAX_ATTACHMENT_BYTES} bytes"),
    )
}

/// Daemon start options.
#[derive(Debug, Clone, Copy)]
pub struct DaemonOptions {
    /// Watcher timings.
    pub watch: WatchConfig,
    /// `CV_CONFIG_DIR` poll interval (2 s in production).
    pub config_poll: Duration,
    /// A replica's link to its hub.
    pub hub: HubTimes,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            watch: WatchConfig::default(),
            config_poll: Duration::from_secs(2),
            hub: HubTimes::default(),
        }
    }
}

/// State shared by every connection and background task.
pub struct Shared {
    config: Config,
    vault_root: PathBuf,
    writer: RwLock<Option<WriterHandle>>,
    state: Arc<Mutex<StateDb>>,
    events: broadcast::Sender<Notification>,
    views: ViewRegistry,
    open_subscribers: AtomicUsize,
    runner: OnceLock<Runner>,
    lookups: Lookups,
    memory: memory::Memory,
    /// The `status` intake line's cached unfinished notes (plan intake-stage-jobs WP-7).
    intake_cache: Arc<crate::intake_status::IntakeCache>,
    /// The hub, on a replica.
    hub: Option<hub::Hub>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("vault_root", &self.vault_root)
            .finish_non_exhaustive()
    }
}

/// A started daemon (writer running, not yet serving).
pub struct Daemon {
    shared: Arc<Shared>,
    writer_join: JoinHandle<()>,
    vault_events: std::sync::mpsc::Receiver<VaultEvent>,
    /// The events of a vault apply finished at start, sent once the event starter listens.
    recovered: Vec<VaultEvent>,
    opts: DaemonOptions,
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon").finish_non_exhaustive()
    }
}

impl Daemon {
    /// Synchronous startup (see the module docs).
    pub fn start(config: Config, opts: DaemonOptions) -> Result<Self> {
        config.create_dirs()?;
        let state = Arc::new(Mutex::new(
            StateDb::open(&config.state_db, now_ms(), QueueConfig::default())
                .with_context(|| format!("opening {}", config.state_db.display()))?,
        ));
        let replica = config.role == Role::Replica;
        if replica {
            deliver::key_old(&state).context("preparing the removal verdicts for the hub")?;
        }
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let fs = VaultFs::live(&config.vault)
            .context("opening the vault")?
            .with_link_write_roots(config.link_write_roots.clone());
        let vault_root = fs.root().to_path_buf();
        // `open` creates the index when absent and rebuilds on a schema/generation mismatch.
        let mut writer = VaultWriter::open(fs, &config.index_db, crate::note_id::sink(&state))
            .context("opening the index")?;
        // Plan tidiness-trash-orphans WP-1: every trash move reaches `trash_entries`.
        trash::install_ledger(&mut writer, Arc::clone(&state));
        // Plan multi-host-replica WP-2: a vault apply that a killed daemon left half done is
        // finished before anything reads the vault; its events wait for `spawn_with`.
        let recovered = crate::vault_apply::recover(&mut writer, APPLY_LOCK_WAIT)
            .context("finishing an interrupted vault apply")?
            .map_or_else(Vec::new, |done| {
                tracing::info!(
                    files = done.files,
                    moves = done.moves,
                    copies = done.copies,
                    "vault apply: finished an interrupted one at start"
                );
                done.events
            });
        // Plan note-identity D1: every vault file keeps a durable id in `note_ids`, bound on the
        // writer thread at the same transition sites (the sink above); rows whose file vanished
        // while the daemon was down are retired here.
        crate::note_id::install(&writer, &state);
        // Plan index-generation-always-published: the writer is the one publisher of every
        // generation it commits from here on (the one `open` produced is the baseline `hello`
        // reports). A broadcast send never blocks the writer thread.
        let gen_events = events.clone();
        writer.set_generation_sink(Box::new(move |n| {
            let _ = gen_events.send(Notification::IndexGeneration { n });
        }));
        let (handle, vault_events, writer_join) =
            cv_vault::spawn_writer_with_watcher(writer, opts.watch).context("starting writer")?;
        let views = ViewRegistry::start_as(
            config.role,
            &config.config_dir,
            &config.index_db,
            Some(&config.state_db),
            events.clone(),
        )
        .context("starting the view host")?;
        // `tracker_items` inserts invalidate `source = "tracker_items"` views (round-5 WP-10).
        lock(&state).set_change_hook(views.change_hook());
        let lookups = Lookups::new(
            &config.config_dir,
            Arc::clone(&state),
            LookupBases::default(),
        );
        let hub = replica.then(|| hub::Hub::new(config.hub_socket.clone(), opts.hub));
        Ok(Self {
            shared: Arc::new(Shared {
                config,
                vault_root,
                writer: RwLock::new(Some(handle)),
                state,
                events,
                views,
                open_subscribers: AtomicUsize::new(0),
                runner: OnceLock::new(),
                lookups,
                memory: memory::Memory::new(),
                intake_cache: Arc::default(),
                hub,
            }),
            writer_join,
            vault_events,
            recovered,
            opts,
        })
    }

    /// Binds the socket, drains the spool, then serves in the background. Call inside a tokio
    /// runtime.
    pub async fn spawn(self) -> Result<RunningDaemon> {
        self.spawn_with(Arc::new(ProductionExecutor)).await
    }

    /// [`Daemon::spawn`] with an injected step executor (tests).
    pub async fn spawn_with(self, executor: Arc<dyn StepExecutor>) -> Result<RunningDaemon> {
        let Self {
            shared,
            writer_join,
            vault_events,
            recovered,
            opts,
        } = self;
        let listener = crate::server::bind(&shared.config.socket)?;
        // Read-sync's own unbounded feed (review D7): created before the bridge starts, so no event
        // precedes the listener's seed and none is ever dropped.
        let (read_tx, read_rx) = tokio::sync::mpsc::unbounded_channel();
        start_event_bridge(&shared, vault_events, read_tx)?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let writer_source: Arc<dyn crate::runner::WriterSource> = Arc::new(Arc::downgrade(&shared));
        let runner = Runner::new(RunnerDeps {
            state: Arc::clone(&shared.state),
            writer: writer_source,
            events: shared.events.clone(),
            executor,
            clock: Arc::new(SystemClock),
            concurrency: GENERAL_SLOTS,
            fast_slots: FAST_SLOTS,
            vault_root: shared.vault_root.clone(),
            index_db: shared.config.index_db.clone(),
            config_dir: shared.config.config_dir.clone(),
            search_db: shared.config.search_db.clone(),
            data_home: shared.config.data_home.clone(),
            automation: shared.config.automation,
            role: shared.config.role,
        });
        // Plan intake-stage-jobs WP-2: a fresh stage job runs only when the stage model admits it.
        runner.set_stage_guard(Arc::new(crate::runner::ModelGuard::new(
            Arc::clone(&shared.state),
            shared.vault_root.clone(),
            shared.config.index_db.clone(),
            shared.config.search_db.clone(),
        )));
        runner.reload_config();
        // Plan intake-foundations WP-3: learned publication hosts from recorded blog rows (local
        // database only, idempotent).
        let seeded = crate::learned_hosts::seed(&shared.state, runner.config().sources(), now_ms());
        if seeded > 0 {
            tracing::info!(seeded, "learned publication hosts seeded");
        }
        if shared.runner.set(runner.clone()).is_err() {
            bail!("runner already started");
        }
        trash::apply_trash_config(&shared);
        trash::start_prune(&shared);
        shared.views.set_config(&runner.config());
        memory::register_gauges(&shared);
        let automation = shared.config.automation == Automation::On;
        let mut tasks = vec![runner.spawn_claim_loop(stop_rx.clone())];
        if automation {
            tasks.extend([
                runner.spawn_event_starter(stop_rx.clone()),
                runner.spawn_scheduler(stop_rx.clone()),
                mail_watch::spawn(runner.clone(), stop_rx.clone()),
            ]);
        } else {
            tracing::info!("automation off: the daemon starts no run on its own");
        }
        if !recovered.is_empty()
            && let Err(e) = shared
                .with_writer(move |w| w.call(move |vw| vw.send_events(recovered)))
                .await
                .and_then(|r| r.map_err(rpc_from_vault))
        {
            tracing::warn!(error = %e.message, "vault apply: events of the finished one not sent");
        }
        // Plan intake-stage-jobs WP-5: the spool drains after the event starter subscribed (a
        // spooled clip's `created` event starts its intake), then the one start-time sweep.
        drain_spool(&shared).await;
        if automation {
            runner.enqueue_startup_sweep();
        }
        tasks.extend([
            tokio::spawn(generation_listener(Arc::clone(&shared), stop_rx.clone())),
            tokio::spawn(read_sync::read_sync_listener(
                Arc::clone(&shared),
                read_rx,
                stop_rx.clone(),
            )),
            tokio::spawn(memory::memory_logger(Arc::clone(&shared), stop_rx.clone())),
            tokio::spawn(memory::idle_release(stop_rx.clone())),
            tokio::spawn(config_poller(
                Arc::clone(&shared),
                opts.config_poll,
                stop_rx.clone(),
            )),
        ]);
        if shared.hub.is_some() {
            tasks.push(tokio::spawn(Arc::clone(&shared).hub_link(stop_rx.clone())));
        }
        let server = tokio::spawn(crate::server::serve(listener, Arc::clone(&shared), stop_rx));
        tracing::info!(socket = %shared.config.socket.display(), "daemon serving");
        Ok(RunningDaemon {
            shared,
            stop_tx,
            server,
            tasks,
            writer_join,
        })
    }
}

/// A serving daemon: the in-process handle WP-9's runner consumes.
pub struct RunningDaemon {
    shared: Arc<Shared>,
    stop_tx: watch::Sender<bool>,
    server: tokio::task::JoinHandle<()>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    writer_join: JoinHandle<()>,
}

impl std::fmt::Debug for RunningDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningDaemon").finish_non_exhaustive()
    }
}

impl RunningDaemon {
    /// The shared daemon state.
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// In-process subscription to every notification (all topics).
    pub fn subscribe(&self) -> broadcast::Receiver<Notification> {
        self.shared.subscribe()
    }

    /// Stops accepting, ends every connection, drops every `WriterHandle`, joins the writer
    /// thread and removes the socket file.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.stop_tx.send(true);
        if let Err(e) = self.server.await {
            tracing::warn!(error = %e, "server task");
        }
        for t in self.tasks {
            t.abort();
            let _ = t.await;
        }
        self.shared.drop_writer();
        let join = self.writer_join;
        tokio::task::spawn_blocking(move || join.join())
            .await
            .map_err(|e| anyhow!("joining writer: {e}"))?
            .map_err(|_| anyhow!("writer thread panicked"))?;
        match std::fs::remove_file(&self.shared.config.socket) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(error = %e, "removing socket"),
        }
        tracing::info!("daemon stopped");
        Ok(())
    }
}

impl Shared {
    /// The resolved config.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The canonical vault root.
    pub fn vault_root(&self) -> &Path {
        &self.vault_root
    }

    /// A `WriterHandle` (the single writer, I2); `None` once shutdown began.
    pub fn writer(&self) -> Option<WriterHandle> {
        read(&self.writer).clone()
    }

    fn drop_writer(&self) {
        *write(&self.writer) = None;
    }

    /// The daemon's single `StateDb` (lock only for a call; never across `.await`).
    pub fn state(&self) -> &Arc<Mutex<StateDb>> {
        &self.state
    }

    /// In-process subscription to every notification.
    pub fn subscribe(&self) -> broadcast::Receiver<Notification> {
        self.events.subscribe()
    }

    /// Broadcasts `n` (no receivers is fine).
    pub fn publish(&self, n: Notification) {
        let _ = self.events.send(n);
    }

    /// The view registry.
    pub fn views(&self) -> &ViewRegistry {
        &self.views
    }

    /// The action runner (set once the daemon is serving).
    pub fn runner(&self) -> Option<&Runner> {
        self.runner.get()
    }

    fn runner_or_err(&self) -> Result<&Runner, RpcError> {
        self.runner()
            .ok_or_else(|| unavailable("runner not started"))
    }

    pub(crate) fn open_subscribers(&self) -> &AtomicUsize {
        &self.open_subscribers
    }

    /// The `hello` result.
    pub fn hello(&self) -> HelloResult {
        HelloResult {
            protocol_version: PROTOCOL_VERSION,
            index_schema: cv_index::SCHEMA_VERSION,
            vault_root: self.vault_root.display().to_string(),
            index_db: self.config.index_db.display().to_string(),
            state_db: self.config.state_db.display().to_string(),
            generation: self.generation(),
        }
    }

    fn generation(&self) -> u64 {
        cv_index::current_generation(&self.config.index_db)
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    /// Handles every request except `hello`/`subscribe` (connection-level): one handler per
    /// method, each returning that method's [`Method::Result`]. On a replica [`hub::route`] decides
    /// first who answers.
    pub async fn handle(&self, req: Request) -> Result<String, RpcError> {
        use cv_protocol::methods as m;
        memory::mark_activity();
        if self.config.role == Role::Replica {
            match hub::route(&req, |id| self.views.is_tracker_view(id)) {
                hub::Route::Local => {}
                hub::Route::Hub => return self.handle_by_hub(req).await,
                hub::Route::Refused(subject) => {
                    return Err(rpc_err(
                        error_codes::INVALID_PARAMS,
                        crate::steps::hub_only_reason(subject),
                    ));
                }
            }
        }
        match req {
            Request::Hello(_) | Request::Subscribe(_) => Err(rpc_err(
                error_codes::INVALID_REQUEST,
                "hello/subscribe are connection-level",
            )),
            Request::WriteNote(p) => reply::<m::WriteNote>(self.write_note(p).await),
            Request::CreateNote(p) => reply::<m::CreateNote>(
                self.create_suffixed(p.path, p.content)
                    .await
                    .map(|path| CreateNoteResult { path }),
            ),
            Request::WriteAttachment(p) => {
                reply::<m::WriteAttachment>(self.write_attachment(p).await)
            }
            Request::Rename(p) => reply::<m::Rename>(self.rename(p).await),
            Request::Delete(p) => reply::<m::Delete>(self.delete(p).await),
            Request::DeletePreview(p) => reply::<m::DeletePreview>(self.delete_preview(p).await),
            Request::DeleteNote(p) => reply::<m::DeleteNote>(self.delete_note(p).await),
            Request::ActionsList => {
                reply::<m::ActionsList>(self.runner_or_err().map(crate::runner::actions_list))
            }
            Request::RunAction(p) => reply::<m::RunAction>(
                crate::runner::run_action(self, self.runner_or_err()?, p).await,
            ),
            Request::Job(p) => reply::<m::Job>(self.job(&p.job_id)),
            Request::Cancel(p) => reply::<m::Cancel>(self.cancel(&p.job_id)),
            Request::JobsList(p) => reply::<m::JobsList>(self.jobs_list(&p)),
            Request::JobRetry(p) => reply::<m::JobRetry>(self.job_retry(&p.job_id)),
            Request::JobsStats(p) => reply::<m::JobsStats>(self.jobs_stats(&p)),
            Request::JobTimeline(p) => reply::<m::JobTimeline>(self.job_timeline(&p.job_id)),
            Request::IntakeList(p) => reply::<m::IntakeList>(self.intake_list(&p)),
            Request::ReconcileIntake(p) => {
                reply::<m::ReconcileIntake>(self.reconcile_intake(p).await)
            }
            Request::RestoreStripped(p) => {
                reply::<m::RestoreStripped>(self.restore_stripped(p).await)
            }
            Request::TrackerSeed(p) => reply::<m::TrackerSeed>(self.tracker_seed(p).await),
            Request::TrackerBackfill(p) => {
                reply::<m::TrackerBackfill>(self.tracker_backfill(p).await)
            }
            Request::IntakeRetry(p) => reply::<m::IntakeRetry>(self.intake_retry(p).await),
            Request::NoteStages(p) => reply::<m::NoteStages>(self.note_stages(&p)),
            Request::Uri(p) => reply::<m::Uri>(self.intake(&p.url).await),
            Request::Status => reply::<m::Status>(self.status_reply().await),
            Request::ViewsList => reply::<m::ViewsList>(Ok(ViewsListResult {
                view_ids: self.views.view_ids(),
            })),
            Request::ViewRun(p) => reply::<m::ViewRun>(
                self.views
                    .run(&p.view_id, p.this_path, p.sort, p.select)
                    .await
                    .map_err(|e| match e {
                        ViewError::NotFound(id) => {
                            rpc_err(error_codes::NOT_FOUND, format!("no view {id}"))
                        }
                        ViewError::Failed(m) => internal(m),
                    }),
            ),
            Request::LookupCurrencies => {
                reply::<m::LookupCurrencies>(self.lookups.currencies().await)
            }
            Request::LookupGeocode(p) => {
                reply::<m::LookupGeocode>(self.lookups.geocode(&p.query).await)
            }
            Request::LookupModels(p) => {
                reply::<m::LookupModels>(self.lookups.models(&p.provider).await)
            }
            Request::LookupChannels(p) => {
                reply::<m::LookupChannels>(self.lookups.channels(&p.ids).await)
            }
            Request::Search(p) => reply::<m::Search>(self.search(&p).await),
            Request::TrackerItemSetStatus(p) => reply::<m::TrackerItemSetStatus>(
                self.set_tracker_status(&p.source_kind, &p.source_key, &p.item_id, p.status),
            ),
            Request::NoteSetBool(p) => reply::<m::NoteSetBool>(self.note_set_bool(p).await),
            Request::MemoryReport(p) => {
                self.memory_report(p);
                reply::<m::MemoryReport>(Ok(()))
            }
            Request::BindNote(p) => reply::<m::BindNote>(self.bind_note(p).await),
            Request::LocateNote(p) => reply::<m::LocateNote>(self.locate_note(p).await),
            Request::ImageDescription(p) => {
                reply::<m::ImageDescription>(self.image_description(p).await)
            }
            Request::ProposeSource(p) => reply::<m::ProposeSource>(self.propose_source(p).await),
            Request::ResolveRemovals(p) => {
                reply::<m::ResolveRemovals>(self.resolve_removals(p).await)
            }
            Request::NextFoldNote(p) => reply::<m::NextFoldNote>(self.next_fold_note(p).await),
            Request::VaultApply(p) => reply::<m::VaultApply>(self.vault_apply(p).await),
            Request::NoteStagesByPath(p) => {
                reply::<m::NoteStagesByPath>(self.note_stages_by_path(&p))
            }
            Request::ImageNarrative(p) => reply::<m::ImageNarrative>(self.image_narrative(&p)),
            Request::DeliverRemovalLabels(p) => {
                reply::<m::DeliverRemovalLabels>(self.accept_removal_labels(p))
            }
            Request::DeliverMail(p) => reply::<m::DeliverMail>(self.deliver_mail(p).await),
            Request::LearnedHosts => reply::<m::LearnedHosts>(self.learned_hosts()),
        }
    }
}

#[cfg(test)]
mod thread_rule_tests {
    use super::*;

    const SLOTS: usize = GENERAL_SLOTS + FAST_SLOTS;

    #[test]
    fn default_is_four_workers_sixteen_blocking() {
        assert_eq!(runtime_threads(SLOTS, 8, None, None), ((4, 16), vec![]));
    }

    #[test]
    fn low_parallelism_caps_workers() {
        let ((w, b), _) = runtime_threads(SLOTS, 2, None, None);
        assert_eq!((w, b), (2, 16));
        assert_eq!(runtime_threads(SLOTS, 0, None, None).0.0, 1);
    }

    #[test]
    fn valid_env_overrides() {
        let ((w, b), warns) = runtime_threads(SLOTS, 8, Some("6"), Some("40"));
        assert_eq!((w, b), (6, 40));
        assert!(warns.is_empty());
        // The blocking cap never drops below the worker count.
        assert_eq!(runtime_threads(SLOTS, 8, Some("20"), Some("5")).0, (20, 20));
    }

    #[test]
    fn invalid_and_zero_env_fall_back_with_warning() {
        let ((w, b), warns) = runtime_threads(SLOTS, 8, Some("abc"), Some("-3"));
        assert_eq!((w, b), (4, 16));
        assert_eq!(warns.len(), 2);
        let ((w, b), warns) = runtime_threads(SLOTS, 8, Some("0"), Some("0"));
        assert_eq!((w, b), (4, 16));
        assert_eq!(warns.len(), 2);
    }
}
