//! Reading pane and toggle/split (WP-3).
//!
//! Per-tab reading state lives in a [`ReadingStore`] keyed by vault path (mode, cached render
//! model, resolved image keys), one entry per document (plan editor-feedback-round-2 WP-7). The render model
//! (`editor_model::render`) is recomputed on a debounce tick only when the buffer's
//! `edit_seq()` (or the index generation) moved, and cached between frames. Clicks resolve
//! through a `cv_index::Resolver` built from the local index (rebuilt per index generation),
//! so links in unsaved text resolve the same way the daemon would resolve them on save.
//!
//! Image handles are pinned per tab in the [`ImageCache`]; see that module for the release points
//! (audit E2) and the handle-release vs renderer-reclamation distinction.

mod accessors;
pub mod fold_controls;
mod links;
mod place;
pub mod resolver;
pub mod selection;
pub mod view;

pub use editor_model::paths::{missing_note_path, rename_target};
pub use editor_model::reading::{invisible_ranges, source_counterpart};
#[cfg(test)]
pub(crate) use place::{INTENTS, probe_op};
pub use place::{Probe, ScrollIntent, probe};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// The note stem (breadcrumb filename input) and link-target decoding: the shared vault-path
/// helpers.
pub use cv_text::vpath::{percent_decode, stem};
use editor_model::render::{self, RenderModel};
use editor_model::visible::VisRun;
use iced::{Element, Subscription, Task};

use crate::app::{Docs, OpenDoc};
use crate::daemon::DaemonClient;
use crate::image_cache::{self, ImageCache};
use crate::message::{CopyFeedback, Message, ReadingMsg};
use crate::source::SourceBuffer;
use crate::theme::Tokens;
use crate::widget::selectable::Selection;
use links::open_link;
use resolver::ResolverCache;

/// Recompute debounce: a change is rendered once `edit_seq` has been stable for one tick.
pub const TICK: Duration = Duration::from_millis(250);
/// Plan round-6 WP-2: how long an armed restore guard waits for the re-created scrollable's
/// first scroll report (it arrives within a frame or two of the activation).
pub const RESTORE_GUARD: Duration = Duration::from_millis(1000);

/// plan round-21 WP-2: how long a code block's copy button reads "Copied".
pub const COPIED_FOR: Duration = Duration::from_millis(1500);

/// A tab's display mode: source / reading / split (D9). New tabs open in Reading (plan
/// editor-cutover-blockers). Persisted per path in `editor.json` (`ui_state::UiState::modes`)
/// as `"source"` / `"reading"` / `"split"` (the spellings of the former `ui_state::Layout`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    Source,
    #[default]
    Reading,
    /// Source left, reading right.
    Split,
}

impl ViewMode {
    /// Source → Reading → Split → Source.
    pub fn next(self) -> Self {
        match self {
            Self::Source => Self::Reading,
            Self::Reading => Self::Split,
            Self::Split => Self::Source,
        }
    }

    /// Ctrl+E (editor-usability-round WP-3): Source ↔ Reading; Split goes to Source.
    pub fn toggle(self) -> Self {
        match self {
            Self::Source => Self::Reading,
            Self::Reading | Self::Split => Self::Source,
        }
    }

    pub fn shows_reading(self) -> bool {
        self != Self::Source
    }

    /// The source buffer is on screen (Source or Split) and needs its shaped `Content`.
    pub fn shows_source(self) -> bool {
        self != Self::Reading
    }
}

/// The fold groups of the note `text` (frontmatter removed first, as the daemon does). A note
/// without the fold marker skips the parse.
fn fold_groups_of(text: &str) -> Vec<cv_ingest::enrich::FoldGroup> {
    if !text.contains(cv_ingest::enrich::FOLD_MARKER) {
        return Vec::new();
    }
    cv_ingest::enrich::fold_groups(editor_model::body::of(text))
}

/// A rendered document.
#[derive(Debug, Clone)]
pub struct Doc {
    /// The buffer `edit_seq()` this was rendered from.
    pub seq: u64,
    /// The buffer `epoch()` (wholesale reload counter) this was rendered from: an external
    /// reload (e.g. a daemon-origin lint write) replaces the text without bumping `edit_seq`
    /// (plan editor-ui-round-3 WP-2).
    pub epoch: u64,
    /// The index generation links/images were resolved against.
    pub generation: Option<u64>,
    /// The [`ReadingStore`] resolver epoch this was resolved against (plan round-5 WP-2): a
    /// file created/deleted/renamed keeps the index generation, so this marks the Doc stale.
    pub resolver_epoch: u64,
    pub model: RenderModel,
    /// Image `src` → resolved vault path (`None` = unresolved); remote images are absent.
    pub images: HashMap<String, Option<String>>,
    /// Plan round-15 WP-4: PDF embed `target` → resolved vault path (`None` = unresolved).
    pub pdfs: HashMap<String, Option<String>>,
    /// WP-R2: the resolved PDF pages this model embeds (the embed consumers keep only these).
    pub pdf_pages: HashSet<crate::pdf::store::PageKey>,
    /// The visible runs in render order (the one walk — the view draws them, the
    /// selection copies them, find counts over them).
    pub runs: Vec<VisRun>,
    /// Plan abstract-removal-confidence-deletion WP-5: the callouts (pre-order ids, see
    /// `editor_model::visible::is_collapsed`) whose fold state is inverted from their marker —
    /// the state `runs` was walked with and the view draws with.
    pub flipped: std::collections::BTreeSet<usize>,
    /// Plan round-6 WP-4: link targets (as [`render::link_targets`] lists them, the string the
    /// view hands to `OpenLink`) that do not resolve — drawn dimmed, menu offers "Create note".
    /// Empty without a daemon (no resolver: nothing is known missing).
    pub unresolved: HashSet<String>,
    /// Plan intake-removals-sources-rescan WP-6: the note's removed-content fold groups
    /// (`cv_ingest::enrich::fold_groups` over the body; never a second parse of the fold), in
    /// document order. Empty for a note without a fold.
    pub fold_groups: Vec<cv_ingest::enrich::FoldGroup>,
    /// Where the fold's Delete / Keep controls are drawn (the first top-level removed callout of
    /// a note with fold groups) and their rows; `None` without groups or such a callout.
    pub fold_controls: Option<fold_controls::FoldControls>,
}

/// WP-5: prunes `flipped` to the foldable callouts of `model`, then walks the visible runs under
/// it; returns the surviving flip set (the Doc's copy) and the runs.
fn walk_folds(
    model: &RenderModel,
    flipped: &mut std::collections::BTreeSet<usize>,
) -> (std::collections::BTreeSet<usize>, Vec<VisRun>) {
    let foldable: HashSet<usize> = editor_model::visible::callout_folds(model)
        .into_iter()
        .filter_map(|(id, f)| f.map(|_| id))
        .collect();
    flipped.retain(|id| foldable.contains(id));
    let runs = editor_model::visible::visible_runs_with(model, flipped);
    (flipped.clone(), runs)
}

/// One document's Reading state: everything per note path, owned by its [`OpenDoc`] — a close
/// drops it and a rename carries it along.
#[derive(Debug, Clone, Default)]
pub struct DocReading {
    pub mode: ViewMode,
    pub doc: Option<Doc>,
    /// Plan abstract-removal-confidence-deletion WP-5: the callout ids whose fold state was
    /// toggled away from their marker. In memory, per open document: a close drops it, so a
    /// reopened note starts at its markers; nothing is written to the note.
    flipped: std::collections::BTreeSet<usize>,
    /// The `edit_seq` seen at the previous tick (debounce).
    seen_seq: Option<u64>,
    /// The pending filename-input edit (absent = shows the stem).
    title: Option<String>,
    /// Plan round-5 WP-1: per-tab (view) place and selection — two tabs on one note keep
    /// their own; keyed by tab id.
    views: HashMap<u64, ViewPlace>,
}

/// One tab's (view's) Reading place on a document (plan round-5 WP-1 "per-tab Reading
/// state").
#[derive(Debug, Clone, Default)]
struct ViewPlace {
    /// plan editor-ui-round-3 WP-6: the top-level block at the viewport's top, from the last
    /// layout probe (`None` = scrolled to the top / not probed yet).
    top: Option<usize>,
    /// Plan round-8 WP-4: the block under the anchor height, from the last layout probe (only
    /// kept while `anchor > 0`; at 0 it is `top`).
    anchor_at: Option<usize>,
    /// Plan round-8 WP-4: the in-flight `scroll_to` probe is a mode-switch carry — placed under
    /// the anchor height instead of at the top.
    carry: bool,
    /// Plan round-6 WP-1: last sent to an edge by Ctrl+PgUp/PgDn (`true` = the end); a mode
    /// switch snaps the other mode to it. Cleared by the next user scroll.
    edge: Option<bool>,
    /// Plan round-5 WP-7: the Reading selection; never collapsed. Cleared whenever the Doc is
    /// replaced by one whose visible runs differ.
    sel: Option<Selection>,
    /// Plan round-5 WP-8: the Source side changed its selection more recently than the Reading
    /// side (Split: the most recent side feeds the action context).
    source_newer: bool,
    /// Plan round-5 WP-1: just (re)activated — the first `on_scroll` (iced reports offset 0
    /// for a re-created scrollable) must re-apply the stored place instead of overwriting it.
    /// Plan round-6 WP-2: armed at an instant and honoured only within [`RESTORE_GUARD`].
    restoring: Option<std::time::Instant>,
    /// plan round-21 WP-2: the code block (visible-run index) whose copy was just clicked; its
    /// timer clears it ([`COPIED_FOR`]). Hover itself is the `hover` widget's (WP-R7, review E1).
    code_copied: Option<usize>,
}

/// Cross-document reading state: the image cache, the shared resolver, and the settings and
/// counters that are not per note. Each document's own state is a [`DocReading`] on its
/// [`crate::app::OpenDoc`]; the path-keyed methods here look it up in the [`Docs`] they are
/// handed (a path with no open document has no state).
#[derive(Debug, Default)]
pub struct ReadingStore {
    pub images: ImageCache,
    /// The App's shared resolver; Docs resolved under an older
    /// [`ResolverCache::epoch`] re-render on the next tick (plan round-5 WP-2).
    pub(crate) resolver: Arc<ResolverCache>,
    /// Render-model recomputations so far (observability + tests).
    pub recomputes: u64,
    /// Plan round-8-intake-views-anchor WP-4: `editor.toml` `scroll_anchor` as a fraction of
    /// the viewport height (0 = top; set by `App::apply_prefs`).
    anchor: f32,
    /// `editor.toml` `[property_types]` (set by `App::apply_prefs`; review E6).
    pub(crate) property_types: editor_model::props::PropTypes,
    /// Plan round-24 WP-3: each vault image's stored description for the session, by image key
    /// (`None` = requested/pending or none stored; present = never requested again).
    pub(crate) descriptions: HashMap<String, Option<String>>,
}

/// The widget id of `path`'s breadcrumb filename input (blur polling).
pub fn title_id(path: &str) -> iced::widget::Id {
    iced::widget::Id::from(format!("reading-title:{path}"))
}

impl DocReading {
    /// Tab `view`'s place, if it has one.
    fn place(&self, view: u64) -> Option<&ViewPlace> {
        self.views.get(&view)
    }

    /// Tab `view`'s place, mutably (created on first use).
    fn place_mut(&mut self, view: u64) -> &mut ViewPlace {
        self.views.entry(view).or_default()
    }

    /// Drops the pending filename edit (the document was renamed).
    pub fn clear_title(&mut self) {
        self.title = None;
    }

    /// Drops every tab's selection (its Doc was replaced by one with other runs).
    fn clear_selections(&mut self) {
        self.views.values_mut().for_each(|v| {
            v.sel = None;
        });
    }
}

/// `path`'s reading state, if the document is open.
fn rd<'a>(docs: &'a Docs, path: &str) -> Option<&'a DocReading> {
    docs.get(path).map(|d| &d.reading)
}

/// [`rd`], mutably.
fn rd_mut<'a>(docs: &'a mut Docs, path: &str) -> Option<&'a mut DocReading> {
    docs.get_mut(path).map(|d| &mut d.reading)
}

impl ReadingStore {
    /// The store with the default image budget (`CV_IMAGE_CACHE_MB`).
    pub fn new() -> Self {
        Self::default()
    }

    /// A store with an explicit image budget (tests).
    pub fn with_image_budget(bytes: usize) -> Self {
        Self {
            images: ImageCache::with_budget(bytes),
            ..Self::default()
        }
    }

    /// `path`'s mode.
    pub fn mode(&self, docs: &Docs, path: &str) -> ViewMode {
        rd(docs, path).map(|t| t.mode).unwrap_or_default()
    }

    /// The filename input's current text for `path`.
    pub fn title<'a>(&self, docs: &'a Docs, path: &'a str) -> &'a str {
        rd(docs, path)
            .and_then(|d| d.title.as_deref())
            .unwrap_or_else(|| stem(path))
    }

    /// Takes (clears) `path`'s pending filename edit.
    pub fn take_title(&mut self, docs: &mut Docs, path: &str) -> Option<String> {
        rd_mut(docs, path)?.title.take()
    }

    /// The last tab of `path` closed: its [`DocReading`] dropped with its
    /// [`crate::app::OpenDoc`]; release its image pins (E2).
    pub fn closed(&mut self, path: &str) {
        self.images.release_owner(path);
    }

    /// Whether note `path` currently embeds `pdf` in a Reading view (the `known` check for an
    /// embed sensor, as [`Self::image_shown`] does for images).
    pub fn pdf_embed_known(&self, docs: &Docs, path: &str, pdf: &str) -> bool {
        self.mode(docs, path).shows_reading()
            && self
                .doc(docs, path)
                .is_some_and(|d| d.pdfs.values().flatten().any(|p| p == pdf))
    }

    /// `from` was renamed to `to` (its [`DocReading`] moved with the [`crate::app::OpenDoc`]):
    /// the `from` image pins move to `to` (plan round-16 WP-3). They used to be released here
    /// (WP-R1, review E5) on the premise that the next render re-pins, but the image sensors
    /// are keyed by image key and survive the rename, so nothing re-pinned and the images
    /// stayed blank until a reopen. The next recompute's `retain_owner(to, ..)` drops keys the
    /// new text no longer embeds.
    pub fn renamed(&mut self, from: &str, to: &str) {
        self.images.rename_owner(from, to);
    }

    /// A filename edit is pending (the breadcrumb's input holds unsubmitted text); the Escape
    /// listener runs then, in any view mode.
    pub fn title_pending(&self, docs: &Docs) -> bool {
        docs.values().any(|d| d.reading.title.is_some())
    }

    /// The tick runs: some tab shows a reading pane (render debounce) or a filename edit is
    /// pending (the breadcrumb's blur poll) — in any view mode, Source-only included (plan
    /// editor-feedback-round-2 WP-6).
    pub fn ticks(&self, docs: &Docs) -> bool {
        self.title_pending(docs) || docs.values().any(|t| t.reading.mode.shows_reading())
    }

    /// The debounce / blur-poll tick, plus the filename editor's Escape (see [`Self::ticks`],
    /// [`Self::title_pending`]). Ctrl+E is no longer listened to here (plan
    /// editor-settings-tab WP-4, audit E1): "Toggle source / reading view" is an ordinary
    /// client command resolved by the effective keymap in `App::on_chord`, so it can be
    /// rebound.
    pub fn subscription(&self, docs: &Docs) -> Subscription<Message> {
        let mut subs = Vec::new();
        if self.title_pending(docs) {
            // The focused text input captures Escape, so listen to captured events too.
            subs.push(iced::event::listen_with(escape));
        }
        if self.ticks(docs) {
            subs.push(iced::time::every(TICK).map(|_| Message::Reading(ReadingMsg::Tick)));
        }
        Subscription::batch(subs)
    }

    /// A tab opened in `mode`: sets the document's mode and, when it shows a reading pane,
    /// renders it now (`render_now`, the open path) or on the next debounce tick (the restore
    /// path, so startup does not render every restored tab inline). Audit E1: no tab is left at
    /// "Rendering…" without a Ctrl+E.
    pub fn register(
        &mut self,
        od: &mut OpenDoc,
        mode: ViewMode,
        render_now: bool,
        daemon: Option<&Arc<dyn DaemonClient>>,
    ) {
        if render_now {
            self.set_mode(od, mode, daemon);
        } else {
            od.reading.mode = mode;
        }
    }

    fn set_mode(
        &mut self,
        od: &mut OpenDoc,
        mode: ViewMode,
        daemon: Option<&Arc<dyn DaemonClient>>,
    ) {
        od.reading.mode = mode;
        if mode.shows_reading() {
            if od.reading.doc.is_none() {
                self.recompute(od, daemon);
            }
        } else {
            // Leaving reading/split: drop the model, places, selections and image pins (E2).
            let entry = &mut od.reading;
            entry.doc = None;
            entry.seen_seq = None;
            entry.views.values_mut().for_each(|v| {
                v.top = None;
                v.sel = None;
            });
            self.images.release_owner(od.buffer.path());
        }
    }

    /// Re-lowers `od`'s buffer, fills transclusions (depth 1), resolves images, and releases
    /// image pins the new model no longer references (E2).
    pub fn recompute(&mut self, od: &mut OpenDoc, daemon: Option<&Arc<dyn DaemonClient>>) {
        let doc = &od.buffer;
        self.recomputes += 1;
        let seq = doc.edit_seq();
        if let Some(d) = daemon {
            self.resolver.refresh(d.as_ref());
        }
        let generation = daemon.and_then(|d| d.index().generation());
        let text = doc.text();
        let fold_groups = fold_groups_of(&text);
        let mut model =
            render::lower_with(&text, render::LowerOptions::default(), &self.property_types);
        let mut fetch = |target: &str| {
            let d = daemon?;
            let path = self.resolve(doc.path(), target)?;
            let (bytes, _) = d.read_file(&path).ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        };
        render::transclude(&mut model, &mut fetch);
        // WP-R10 (review D2): callout identity is stamped once, after transclusion.
        render::stamp_callouts(&mut model);
        let images: HashMap<String, Option<String>> = render::images(&model)
            .into_iter()
            .filter(|(_, remote)| !remote)
            .map(|(src, _)| {
                let target = percent_decode(&src);
                let key = self.resolve(doc.path(), &target);
                (src, key)
            })
            .collect();
        let embeds = render::pdf_embeds(&model);
        let pdfs: HashMap<String, Option<String>> = embeds
            .iter()
            .map(|(target, _)| {
                let key = self.resolve(doc.path(), &percent_decode(target));
                (target.clone(), key)
            })
            .collect();
        let pdf_pages: HashSet<crate::pdf::store::PageKey> = embeds
            .into_iter()
            .filter_map(|(t, page)| {
                let path = pdfs.get(&t)?.clone()?;
                Some(crate::pdf::store::PageKey {
                    path,
                    page: (page as usize).saturating_sub(1),
                })
            })
            .collect();
        let unresolved: HashSet<String> = if daemon.is_some() {
            // WP-R7 (review E2): one key form — the bare target, as the spans carry it.
            render::link_targets(&model)
                .iter()
                .map(|t| editor_model::link_at::split_href(t).0.to_owned())
                .filter(|bare| self.resolve(doc.path(), &percent_decode(bare)).is_none())
                .collect()
        } else {
            HashSet::new()
        };
        let keep: HashSet<String> = images.values().flatten().cloned().collect();
        if let Some(d) = daemon {
            // Plan round-5 WP-2: header-read sizes so placeholders take the image's height.
            for key in &keep {
                self.images.note_dims(key, d.vault_root());
            }
        }
        self.images.retain_owner(doc.path(), &keep);
        let (flipped, runs) = walk_folds(&model, &mut od.reading.flipped);
        let resolver_epoch = self.resolver.epoch();
        let epoch = doc.epoch();
        let entry = &mut od.reading;
        // Plan round-5 WP-7: run indices / byte offsets shift with a new Doc — but a re-render
        // that walks the very same runs (a resolver or index refresh after an unrelated vault
        // change) leaves every selection position valid, so the selection is kept then.
        if entry.doc.as_ref().is_none_or(|d| d.runs != runs) {
            entry.clear_selections();
        }
        entry.seen_seq = Some(seq);
        let fold_controls = fold_controls::controls(&model.blocks, &fold_groups);
        entry.doc = Some(Doc {
            seq,
            epoch,
            generation,
            resolver_epoch,
            model,
            images,
            pdfs,
            pdf_pages,
            runs,
            flipped,
            unresolved,
            fold_groups,
            fold_controls,
        });
    }

    /// Plan abstract-removal-confidence-deletion WP-5: flips the fold state of callout `id` of
    /// `od`'s current Doc and re-walks the runs. An id that is not a foldable callout of the
    /// shown Doc (out of range, plain, no Doc) is ignored — no state change.
    pub fn toggle_fold(&mut self, od: &mut OpenDoc, id: usize) {
        let Some(doc) = od.reading.doc.as_ref() else {
            return;
        };
        let foldable = editor_model::visible::callout_folds(&doc.model)
            .iter()
            .any(|&(i, f)| i == id && f.is_some());
        if !foldable {
            return;
        }
        if !od.reading.flipped.remove(&id) {
            od.reading.flipped.insert(id);
        }
        Self::rewalk(od);
    }

    /// WP-R10 (review D3): re-walks the shown Doc's runs under the current flip set — no file
    /// I/O, no re-lowering — and clears the selections only if the runs differ.
    fn rewalk(od: &mut OpenDoc) {
        let entry = &mut od.reading;
        let Some(doc) = entry.doc.as_mut() else {
            return;
        };
        let (flipped, runs) = walk_folds(&doc.model, &mut entry.flipped);
        let changed = doc.runs != runs;
        doc.flipped = flipped;
        doc.runs = runs;
        if changed {
            entry.clear_selections();
        }
    }

    /// Debounce: re-render `od` once its `edit_seq` held still for a tick (or the index moved).
    fn tick(&mut self, od: &mut OpenDoc, daemon: Option<&Arc<dyn DaemonClient>>) {
        let generation = daemon.and_then(|d| d.index().generation());
        let doc = &od.buffer;
        let entry = &mut od.reading;
        if !entry.mode.shows_reading() {
            return;
        }
        let seq = doc.edit_seq();
        let resolver_epoch = self.resolver.epoch();
        let stale = match &entry.doc {
            None => true,
            Some(d) => {
                d.seq != seq
                    || d.epoch != doc.epoch()
                    || d.generation != generation
                    || d.resolver_epoch != resolver_epoch
            }
        };
        if !stale {
            return;
        }
        // A reload (epoch moved) or a vault membership change is a settled replacement: render
        // it now, no debounce.
        let reloaded = entry
            .doc
            .as_ref()
            .is_some_and(|d| d.epoch != doc.epoch() || d.resolver_epoch != resolver_epoch);
        if reloaded || entry.seen_seq == Some(seq) || entry.doc.is_none() {
            self.recompute(od, daemon);
        } else {
            entry.seen_seq = Some(seq);
        }
    }

    /// Plan round-6 WP-2: vault file `path` changed (any kind) — only its own header-read size
    /// is dropped; every other image keeps its placeholder size across resolver invalidation.
    pub fn file_changed(&mut self, path: &str) {
        self.images.forget_dims_of(path);
    }

    /// `tab` shows image `key`: pins it (copy `instance`), and starts an off-thread load on a miss.
    fn image_shown(
        &mut self,
        docs: &Docs,
        tab: &str,
        (view, instance): (u64, usize),
        key: &str,
        width: f32,
        daemon: Option<&Arc<dyn DaemonClient>>,
    ) -> Task<Message> {
        // Only keys this tab's current model resolved are loadable (remote URLs never are).
        let known = self
            .doc(docs, tab)
            .is_some_and(|d| d.images.values().flatten().any(|k| k == key));
        // WP-R2 (review E2): a failed image is not reloaded until its file changes.
        if !known || !self.mode(docs, tab).shows_reading() || self.images.failure(key).is_some() {
            return Task::none();
        }
        let Some(d) = daemon else {
            return Task::none();
        };
        let describe = self.describe_task(d, key);
        let load = if self
            .images
            .show_at(&image_cache::view_owner(tab, view), key, instance)
        {
            image_cache::load_task(
                Arc::clone(d),
                key.to_owned(),
                image_cache::decode_width(width),
                |key, result| Message::MediaLoaded {
                    key: crate::message::MediaKey::Image(key),
                    result,
                },
            )
        } else {
            Task::none()
        };
        Task::batch([describe, load])
    }

    /// Plan round-24 WP-3: requests vault image `key`'s description once per session, on the
    /// blocking pool (an error, incl. an old daemon's method-not-found, caches "none").
    fn describe_task(&mut self, d: &Arc<dyn DaemonClient>, key: &str) -> Task<Message> {
        if self.descriptions.contains_key(key) {
            return Task::none();
        }
        self.descriptions.insert(key.to_owned(), None);
        let d = Arc::clone(d);
        let k = key.to_owned();
        let key = key.to_owned();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || d.image_description(&k))
                    .await
                    .ok()
                    .and_then(|r| {
                        r.map_err(|e| tracing::debug!(error = %e, "image_description dropped"))
                            .ok()
                    })
                    .flatten()
            },
            move |narrative| {
                Message::Reading(ReadingMsg::ImageDescribed {
                    key: key.clone(),
                    narrative,
                })
            },
        )
    }
}

fn escape(e: iced::Event, _: iced::event::Status, _: iced::window::Id) -> Option<Message> {
    match e {
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            ..
        }) => Some(Message::Reading(ReadingMsg::TitleRevert)),
        _ => None,
    }
}

/// What [`update`] asks the app to do (the one effect shape `App` drains, as
/// `views::Effect`; replaces the store's outbox fields).
pub enum Effect {
    /// Run this task (probes, scrolls, image loads, clipboard, a resolved link's open).
    Task(Task<Message>),
    /// plan round-5 WP-3: a status-bar notice.
    Notice(crate::app::Severity, String),
    /// WP-R3 (review E7): a resolved link click; `App` places the open per the held modifiers.
    OpenPath(String, Option<String>),
    /// Plan round-6 WP-4: an unresolved vault link `target` was clicked; `App` warns or
    /// creates it per `editor.toml` `missing_link`.
    MissingLink(String),
}

/// The reading update.
pub fn update(
    store: &mut ReadingStore,
    msg: ReadingMsg,
    docs: &mut Docs,
    active: Option<&str>,
    daemon: Option<&Arc<dyn DaemonClient>>,
) -> Vec<Effect> {
    let mut fx = Vec::new();
    let task = update_store(store, msg, docs, active, daemon, &mut fx);
    fx.push(Effect::Task(task));
    fx
}

fn update_store(
    store: &mut ReadingStore,
    msg: ReadingMsg,
    docs: &mut Docs,
    active: Option<&str>,
    daemon: Option<&Arc<dyn DaemonClient>>,
    fx: &mut Vec<Effect>,
) -> Task<Message> {
    match msg {
        ReadingMsg::CycleMode => {
            if let Some(path) = active {
                let next = store.mode(docs, path).toggle();
                if let Some(od) = docs.get_mut(path) {
                    store.set_mode(od, next, daemon);
                }
            }
        }
        ReadingMsg::SetMode { path, mode } => {
            if let Some(od) = docs.get_mut(&path) {
                store.set_mode(od, mode, daemon);
            }
        }
        ReadingMsg::Scrolled { path, view, y } => {
            // Plan round-6 WP-1: a report away from the recorded edge (never the re-created
            // scrollable's first report, nor a snap landing on the edge) clears it. NaN (no
            // scroll range) keeps it.
            if !store.is_restoring(docs, view)
                && let Some(bottom) = store.edge(docs, &path, view)
                && (if bottom { y < 0.999 } else { y > 0.001 })
            {
                store.clear_edge(docs, &path, view);
            }
            if let Some(od) = docs.get_mut(&path)
                && let Some(blocks) = od.reading.doc.as_ref().map(|d| d.model.blocks.len())
            {
                // Plan round-5 WP-1: the first scroll report after a (re)activation is the
                // re-created scrollable's offset 0 — re-apply the stored place instead.
                // Plan round-6 WP-2: an expired guard is dropped without re-applying.
                let v = od.reading.place_mut(view);
                let again = v
                    .restoring
                    .take()
                    .is_some_and(|at| at.elapsed() < RESTORE_GUARD)
                    .then_some(v.top)
                    .flatten();
                return probe(&path, view, blocks, again);
            }
        }
        ReadingMsg::Probed {
            path,
            view,
            probe,
            scroll_to,
        } => {
            let Some(p) = probe else {
                return Task::none();
            };
            let anchor = store.anchor;
            let Some(od) = docs.get_mut(&path) else {
                return Task::none();
            };
            let v = od.reading.place_mut(view);
            match scroll_to {
                Some(b) => {
                    v.top = Some(b);
                    let carry = std::mem::take(&mut v.carry);
                    if let Some(y) = p.block_offset(b) {
                        // Plan round-8 WP-4: a carry puts the block under the anchor height,
                        // clamped to the scrollable's range here (anchor 0 = today's `y`).
                        let y = if carry && anchor > 0.0 {
                            v.anchor_at = Some(b);
                            p.anchored_offset(y, anchor)
                        } else {
                            y
                        };
                        return ScrollIntent::ScrollTo { path, view, y }.task();
                    }
                }
                None => match p.anchor_block(0.0) {
                    Some(b) => {
                        if anchor > 0.0
                            && let Some(a) = p.anchor_block(anchor)
                        {
                            v.anchor_at = Some(a);
                        }
                        v.top = Some(b);
                    }
                    None => {
                        v.anchor_at = None;
                        v.top = None;
                    }
                },
            }
        }
        ReadingMsg::Tick => {
            for od in docs.values_mut() {
                store.tick(od, daemon);
            }
            // Blur poll: a pending filename edit whose input lost focus is submitted.
            let polls: Vec<Task<Message>> = docs
                .iter()
                .filter(|(_, d)| d.reading.title.is_some())
                .map(|(p, _)| {
                    let path = p.to_owned();
                    iced::widget::operation::is_focused(title_id(p)).map(move |focused| {
                        Message::Reading(ReadingMsg::TitleFocus {
                            path: path.clone(),
                            focused,
                        })
                    })
                })
                .collect();
            return Task::batch(polls);
        }
        ReadingMsg::TitleInput { path, value } => {
            if let Some(od) = docs.get_mut(&path) {
                od.reading.title = Some(value);
            }
        }
        ReadingMsg::TitleRevert => docs.values_mut().for_each(|d| d.reading.title = None),
        ReadingMsg::Select { path, view, sel } => store.set_selection(docs, &path, view, sel),
        // Plan round-5 WP-7: a finished selection gesture goes to PRIMARY (as Source does).
        ReadingMsg::SelectDone { path, view } => {
            if let Some(text) = store.selection_text(docs, &path, view) {
                return iced::clipboard::write_primary(text);
            }
        }
        ReadingMsg::Copy {
            text,
            feedback: CopyFeedback::Block { path, view, run },
        } => {
            if let Some(d) = rd_mut(docs, &path) {
                d.place_mut(view).code_copied = Some(run);
            }
            return Task::batch([
                iced::clipboard::write(text),
                Task::perform(
                    // Built lazily inside the async block (it needs the executor's reactor).
                    async { tokio::time::sleep(COPIED_FOR).await },
                    move |()| {
                        Message::Reading(ReadingMsg::CodeCopiedDone {
                            path: path.clone(),
                            view,
                            run,
                        })
                    },
                ),
            ]);
        }
        ReadingMsg::CodeCopiedDone { path, view, run } => {
            if let Some(d) = rd_mut(docs, &path) {
                let v = d.place_mut(view);
                if v.code_copied == Some(run) {
                    v.code_copied = None;
                }
            }
        }
        // Buffer edits and renames need the app (tabs, explorer, saves): handled in `App`.
        ReadingMsg::ToggleTask { .. }
        | ReadingMsg::ToggleProp { .. }
        | ReadingMsg::GoToEdge { .. }
        // The status-bar notice is the app's (WP-R7, Decision 7).
        | ReadingMsg::Copy {
            feedback: CopyFeedback::Notice,
            ..
        }
        | ReadingMsg::TitleSubmit { .. }
        | ReadingMsg::TitleFocus { .. } => {}
        // Handled by `App` before it reaches the reading reducer (it saves, then asks the daemon).
        ReadingMsg::Removals { .. } => {}
        ReadingMsg::ToggleFold { path, callout } => {
            if let Some(od) = docs.get_mut(&path) {
                store.toggle_fold(od, callout);
            }
        }
        ReadingMsg::OpenLink {
            src,
            target,
            fragment,
        } => {
            return open_link(store, src, target, fragment, daemon, fx);
        }
        ReadingMsg::ImageShown {
            tab,
            view,
            key,
            instance,
            width,
        } => {
            return store.image_shown(docs, &tab, (view, instance), &key, width, daemon);
        }
        ReadingMsg::ImageDescribed { key, narrative } => {
            store.descriptions.insert(key, narrative);
        }
        ReadingMsg::ImageHidden {
            tab,
            view,
            key,
            instance,
        } => {
            store
                .images
                .hide_at(&image_cache::view_owner(&tab, view), &key, instance);
        }
    }
    Task::none()
}

/// The image-failure notice: the image's basename and a one-line, short reason.
pub fn image_failure_text(key: &str, err: &str) -> String {
    let base = key.rsplit('/').next().unwrap_or(key);
    let reason: String = err.lines().next().unwrap_or("").chars().take(60).collect();
    format!("image failed to load: {base} ({reason})")
}

/// The active tab's body: source, reading, or split (source left, reading right). `view` is
/// the showing tab's id (per-view image pins, plan editor-feedback-round-2 WP-7). `find` is the
/// focused pane's find bar when this is its active tab: both sides derive their find paint from
/// it at view time.
#[allow(clippy::too_many_arguments)] // one render site; a context struct would only rename these
pub fn tab_body<'a>(
    store: &'a ReadingStore,
    docs: &'a Docs,
    views: &'a crate::views::ViewStore,
    pdfs: &'a crate::pdf::store::PdfStore<iced::widget::image::Handle>,
    doc: &'a SourceBuffer,
    view: u64,
    t: Tokens,
    transparent: bool,
    font_size: f32,
    keymap: &'a crate::palette::Keymap,
    focused: bool,
    find: Option<&'a crate::find::FindBar>,
    link: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    use iced::Length;
    use iced::widget::{container, row};
    // plan editor-settings-tab WP-2 (audit M1): `editor.toml` `font_size` drives both panes.
    let scale = view::reading_scale(font_size);
    let paint = find.and_then(crate::find::FindBar::reading_paint);
    let reading = || {
        view::reading(
            store,
            docs,
            views,
            pdfs,
            doc.path(),
            doc.note_id(),
            view,
            t,
            scale,
            focused,
            paint,
        )
    };
    match store.mode(docs, doc.path()) {
        ViewMode::Source => crate::source::view(doc, t, transparent, font_size, keymap, find, link),
        ViewMode::Reading => reading(),
        ViewMode::Split => row![
            container(crate::source::view(
                doc,
                t,
                transparent,
                font_size,
                keymap,
                find,
                link
            ))
            .width(Length::FillPortion(1)),
            container(reading()).width(Length::FillPortion(1)),
        ]
        .spacing(12)
        .into(),
    }
}

/// plan editor-ui-round-3 WP-6: the widget id of top-level reading block `i` of `path` in tab
/// `view` (plan round-5 WP-1: per tab, so a probe never mixes two panes showing one note).
pub fn block_id(path: &str, view: u64, i: usize) -> iced::widget::Id {
    iced::widget::Id::from(format!("reading-block:{view}:{path}:{i}"))
}

#[cfg(test)]
mod ligature_tests;
#[cfg(test)]
mod link_menu_tests;
#[cfg(test)]
mod selection_tests;
#[cfg(test)]
pub(crate) mod tests;
