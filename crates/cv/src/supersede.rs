//! The intake supersede engine (plan `auto-intake-sprint` WP-3).
//!
//! An incoming item (a tracker post, a mail, a clip) is resolved against the vault before its
//! caller creates or records anything:
//!
//! 1. **identity**: index notes whose `source` (canonicalized on both sides,
//!    [`cv_ingest::identity`] match keys, with the publication-scoped key) or `post-id` equals one of the item's keys;
//! 2. otherwise **containment**: notes from the same source (index `source` host, and an
//!    overlapping `author` when both have one, plus `tracker_items` rows of the caller's source
//!    with a `note_path`) dated within ±`[supersede] window_days` of the item (a missing date is in
//!    window; date equality is never required); the best containment either way ≥ the threshold.
//!    A body too short to shingle (under 4 words), on either side, never matches this way.
//!
//! The pair is then decided ([`cv_ingest::supersede::decide`]): `Kept` (the existing note stays),
//! `Replaced` (the incoming body replaces the note's body in place; frontmatter is kept except
//! `access`/`complete`/`word-count`/`via` (rewritten), the enrich stamp (`enriched`,
//! `enrich-model`, `enrich-miss`; cleared) and a blank `publication` (filled); the old text is
//! first saved to `<state dir>/superseded/<hash>-<ms>.md`, and a failed save aborts to `Kept`),
//! or `New` (no match; the caller creates its own note). The caller's own path is
//! excluded from every candidate set (audit B1), so a sole clip resolves `New`, never itself.
//!
//! Finalize (audit M2): the tracker rows of the resolved note (by `note_path`, else by the
//! incoming URLs) get the **resolved** body's `access`/`complete`, and are ticked (`status = x`)
//! only when that body is complete. A match alone never ticks.
//!
//! **Precondition:** callers hold [`cv_actions::INTAKE_IDENTITY_KEY`] (a step-intrinsic queue
//! resource key, [`cv_actions::StepKind::intrinsic_resource_keys`]) from resolve through their
//! own create/record, so no two intake jobs resolve and commit concurrently.

use std::collections::{BTreeSet, HashMap};

use chrono::NaiveDate;
use cv_actions::pipelines::{Publication, SourcesConfig, SupersedeConfig};
use cv_actions::sources::LearnedRow;
use cv_ingest::access::Access;
use cv_ingest::identity::PublicationHosts;
use cv_ingest::identity::{MatchKeys, row_keys, url_probe, value_keys};
use cv_ingest::supersede::{Decision, Side, decide, overlap};
use cv_note::{FrontmatterDoc, JsValue, calculate_word_count};
use cv_text::similar::Shingles;
use cv_text::url_canon::canonical_bare_host;

use crate::note_facts::{CONFLICT_KEY, doc_is_conflict_copy, is_conflict_copy};
use crate::steps::{StepCtx, StepError};

/// Where an incoming item came from (the replaced note's `via`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A feed tracker (`via: rss`).
    Tracker,
    /// A newsletter mail (`via: email`).
    Mail,
    /// A web clip (`via: clip`).
    Clip,
}

impl Origin {
    /// The `via` frontmatter value.
    #[must_use]
    pub fn via(self) -> &'static str {
        match self {
            Origin::Tracker => "rss",
            Origin::Mail => "email",
            Origin::Clip => "clip",
        }
    }
}

/// An item to resolve.
#[derive(Debug, Clone)]
pub struct Incoming<'a> {
    /// The caller's own vault path (a clip already written), excluded from every candidate set.
    pub own_path: Option<&'a str>,
    /// The item's URLs (identity keys are derived from each).
    pub urls: Vec<String>,
    /// The caller's `tracker_items` source (`source_kind`, `source_key`), when it has one.
    pub source: Option<(&'a str, &'a str)>,
    /// Author names (bare or `[[wikilinks]]`).
    pub authors: Vec<String>,
    /// The source host; `None` = the first URL's canonical domain.
    pub host: Option<String>,
    /// Published date (`None` = every candidate is in window).
    pub published: Option<NaiveDate>,
    /// The delivered body, markdown.
    pub body_md: &'a str,
    /// Publication audience, when probed.
    pub access: Option<Access>,
    /// Whether `body_md` is the whole item (`None` = unknown).
    pub complete: Option<bool>,
    /// The source row's `publication` (plan intake-round-2-clean-dedupe-reading WP-3): set on a
    /// replaced note only when it has none, never overwritten.
    pub publication: Option<&'a str>,
    /// Where the item came from.
    pub origin: Origin,
}

/// The engine's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// An existing note stays as it is (the incoming item is its duplicate).
    Kept,
    /// The existing note's body was replaced by the incoming one.
    Replaced,
    /// No match: the caller keeps or creates its own note.
    New,
}

/// The resolved note and the evidence of its (resolved) body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The resolved existing note (`None` for [`Action::New`]); never the caller's own path.
    pub path: Option<String>,
    /// What happened.
    pub action: Action,
    /// The resolved body's `access` (`Kept`: the note's; `Replaced`: the incoming, else the note's).
    pub access: Option<String>,
    /// The resolved body's `complete`.
    pub complete: Option<bool>,
}

impl Resolved {
    fn new_item() -> Self {
        Self {
            path: None,
            action: Action::New,
            access: None,
            complete: None,
        }
    }
}

/// One indexed note's source facts.
#[derive(Debug, Clone, Default)]
struct NoteMeta {
    host: Option<String>,
    authors: BTreeSet<String>,
    date: Option<NaiveDate>,
}

/// The identity map and per-note source facts, built once per step run.
#[derive(Debug, Clone, Default)]
pub struct SupersedeIndex {
    by_key: HashMap<String, BTreeSet<String>>,
    notes: HashMap<String, NoteMeta>,
    pubs: PublicationHosts,
    /// Conflict copies ([`crate::note_facts::is_conflict_copy`]): never indexed or matched.
    conflicts: BTreeSet<String>,
}

/// Every host of `p` ([`Publication::hosts`], feed hosts included), as written (callers compare
/// in `www.`-free lowercase form).
#[must_use]
pub fn publication_host_list(p: &Publication) -> Vec<String> {
    p.hosts().map(|(h, _)| h).collect()
}

/// The host → record `name` map of every publication (plan sources-publication-model WP-3):
/// the data behind the publication-scoped identity key. First record wins a shared host. Hosts
/// are each record's effective hosts (configured, then learned: plan intake-foundations WP-3).
#[must_use]
pub fn publication_hosts(sources: &SourcesConfig, learned: &[LearnedRow]) -> PublicationHosts {
    let mut m = PublicationHosts::default();
    for (p, hosts) in sources.effective_hosts(learned) {
        for h in hosts {
            m.insert(&h, &p.name);
        }
    }
    m
}

fn json_strings(v: &serde_json::Value) -> Vec<String> {
    match v {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(a) => a.iter().flat_map(json_strings).collect(),
        _ => Vec::new(),
    }
}

/// `[[Name|alias]]` / `Name` → `name`.
fn norm_author(a: &str) -> String {
    let a = a.trim().trim_start_matches("[[").trim_end_matches("]]");
    a.split('|').next().unwrap_or(a).trim().to_lowercase()
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim().get(..10)?, "%Y-%m-%d").ok()
}

impl SupersedeIndex {
    /// Scans the index once: every note's `source` and `post-id` (identity), host, `author` and
    /// `published`/`created` date.
    pub fn build(ctx: &StepCtx<'_>) -> Result<Self, StepError> {
        let reader = ctx.index()?;
        let q = reader.query();
        let rows = |key: &str| Ok::<_, StepError>(q.md_props_with_key(key)?);
        let mut idx = Self {
            pubs: publication_hosts(
                ctx.config.sources(),
                &crate::learned_hosts::rows(&ctx.state()),
            ),
            ..Self::default()
        };
        for r in rows(CONFLICT_KEY)? {
            if is_conflict_copy(std::slice::from_ref(&r)) {
                idx.conflicts.insert(r.path);
            }
        }
        for r in rows("source")? {
            for s in json_strings(&r.value) {
                idx.insert_identity(&r.path, &s);
                if let Some(h) = canonical_bare_host(&s) {
                    idx.notes.entry(r.path.clone()).or_default().host = Some(h);
                }
            }
        }
        for r in rows("post-id")? {
            for s in json_strings(&r.value) {
                idx.insert_identity(&r.path, &s);
            }
        }
        for r in rows("author")? {
            let m = idx.notes.entry(r.path.clone()).or_default();
            m.authors.extend(
                json_strings(&r.value)
                    .iter()
                    .map(|a| norm_author(a))
                    .filter(|a| !a.is_empty()),
            );
        }
        // `published` wins over `created`.
        for key in ["created", "published"] {
            for r in rows(key)? {
                if let Some(d) = json_strings(&r.value).first().and_then(|s| parse_date(s)) {
                    idx.notes.entry(r.path.clone()).or_default().date = Some(d);
                }
            }
        }
        idx.notes.retain(|p, _| !idx.conflicts.contains(p));
        Ok(idx)
    }

    /// Records `path` under every identity key of `value` (a URL or a post id).
    pub fn insert_identity(&mut self, path: &str, value: &str) {
        if self.conflicts.contains(path) {
            return;
        }
        for k in value_keys(value, &self.pubs, None) {
            self.by_key.entry(k).or_default().insert(path.to_owned());
        }
    }

    /// The publication hosts the index derives its keys with.
    #[must_use]
    pub fn pubs(&self) -> &PublicationHosts {
        &self.pubs
    }

    /// Notes matching any of `keys` (from [`cv_ingest::identity`]), sorted, `exclude` left out.
    #[must_use]
    pub fn key_matches(&self, keys: &MatchKeys, exclude: Option<&str>) -> Vec<String> {
        let mut out = BTreeSet::new();
        for k in keys {
            if let Some(ps) = self.by_key.get(k) {
                out.extend(ps.iter().filter(|p| Some(p.as_str()) != exclude).cloned());
            }
        }
        out.into_iter().collect()
    }

    /// Notes matching any identity key of `urls`, sorted, `exclude` left out.
    #[must_use]
    pub fn identity_matches(&self, urls: &[String], exclude: Option<&str>) -> Vec<String> {
        let keys: MatchKeys = urls
            .iter()
            .flat_map(|u| value_keys(u, &self.pubs, None))
            .collect();
        self.key_matches(&keys, exclude)
    }

    /// Whether the note at `path` has a `source` link of its own.
    #[must_use]
    pub fn has_source_link(&self, path: &str) -> bool {
        self.notes.get(path).is_some_and(|m| m.host.is_some())
    }

    /// Whether any note matches `url` by identity.
    #[must_use]
    pub fn has_identity(&self, url: &str) -> bool {
        !self.identity_matches(&[url.to_owned()], None).is_empty()
    }
}

/// An existing note's text split into what the engine needs.
struct Existing {
    side: Side,
    access: Option<String>,
    complete: Option<bool>,
}

fn load(ctx: &StepCtx<'_>, path: &str) -> Result<Option<Existing>, StepError> {
    let Some((bytes, _)) = ctx.read(path)? else {
        return Ok(None);
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    let doc = FrontmatterDoc::new(text.as_str());
    let access = doc.get_str("access");
    let complete = doc.get_bool("complete");
    let body = doc.body();
    let side = Side {
        words: words(body),
        complete,
        shingles: Shingles::from_text(body),
    };
    Ok(Some(Existing {
        side,
        access,
        complete,
    }))
}

/// The engine's word count of a note body.
pub(crate) fn words(body: &str) -> u64 {
    u64::try_from(calculate_word_count(body)).unwrap_or(u64::MAX)
}

/// Content candidates of `inc` (same source, in window), own path excluded.
fn content_candidates(
    ctx: &StepCtx<'_>,
    idx: &SupersedeIndex,
    cfg: &SupersedeConfig,
    inc: &Incoming<'_>,
) -> Result<BTreeSet<String>, StepError> {
    let in_window = |d: Option<NaiveDate>| match (d, inc.published) {
        (Some(a), Some(b)) => (a - b).num_days().abs() <= i64::from(cfg.window_days),
        _ => true,
    };
    let host = inc
        .host
        .clone()
        .or_else(|| inc.urls.iter().find_map(|u| canonical_bare_host(u)));
    let authors: BTreeSet<String> = inc
        .authors
        .iter()
        .map(|a| norm_author(a))
        .filter(|a| !a.is_empty())
        .collect();
    let mut out = BTreeSet::new();
    if let Some(h) = &host {
        for (p, m) in &idx.notes {
            if m.host.as_ref() != Some(h) || !in_window(m.date) {
                continue;
            }
            if !authors.is_empty() && !m.authors.is_empty() && m.authors.is_disjoint(&authors) {
                continue;
            }
            out.insert(p.clone());
        }
    }
    if let Some((kind, key)) = inc.source {
        let rows = ctx
            .state()
            .tracker_items_for_source(kind, key, 512)
            .map_err(|e| StepError::failed(format!("state: {e}")))?;
        for r in rows {
            let Some(p) = r.note_path else { continue };
            if idx.conflicts.contains(&p) {
                continue;
            }
            let date = idx
                .notes
                .get(&p)
                .and_then(|m| m.date)
                .or_else(|| parse_date(&r.day));
            if in_window(date) {
                out.insert(p);
            }
        }
    }
    if let Some(own) = inc.own_path {
        out.remove(own);
    }
    Ok(out)
}

/// The note an item resolves to and the decision taken on it (identity first, then content).
fn choose(
    ctx: &StepCtx<'_>,
    idx: &SupersedeIndex,
    cfg: &SupersedeConfig,
    inc: &Incoming<'_>,
    incoming: &Side,
) -> Result<Option<(String, Existing, Decision)>, StepError> {
    let mut chosen: Option<(String, Existing, Decision)> = None;
    // A conflict copy as the incoming side matches nothing, so it replaces nothing.
    if let Some(own) = inc.own_path
        && let Some((bytes, _)) = ctx.read(own)?
        && doc_is_conflict_copy(&FrontmatterDoc::new(
            String::from_utf8_lossy(&bytes).as_ref(),
        ))
    {
        return Ok(None);
    }
    for p in idx.identity_matches(&inc.urls, inc.own_path) {
        if let Some(e) = load(ctx, &p)? {
            let d = decide(&e.side, incoming, true, cfg.threshold_percent);
            chosen = Some((p, e, d));
            break;
        }
    }
    // A body of under `SHINGLE_WORDS` words ("Read more") is contained in any note that has those
    // words, so on either side it is matched by identity only.
    if chosen.is_none() && !incoming.shingles.is_short() {
        let mut best: Option<(f64, String, Existing)> = None;
        for p in content_candidates(ctx, idx, cfg, inc)? {
            let Some(e) = load(ctx, &p)? else { continue };
            if e.side.shingles.is_short() {
                continue;
            }
            let c = overlap(&e.side.shingles, &incoming.shingles);
            if c * 100.0 >= f64::from(cfg.threshold_percent.min(100))
                && best.as_ref().is_none_or(|(b, _, _)| c > *b)
            {
                best = Some((c, p, e));
            }
        }
        if let Some((_, p, e)) = best {
            let d = decide(&e.side, incoming, false, cfg.threshold_percent);
            chosen = Some((p, e, d));
        }
    }
    Ok(chosen)
}

/// What [`resolve`] would answer for `inc`, with no write and no tracker change (a dry run's
/// view; a `Replace` that [`resolve`] could not save the old body for would really be `Kept`).
pub fn preview(
    ctx: &StepCtx<'_>,
    idx: &SupersedeIndex,
    cfg: &SupersedeConfig,
    inc: &Incoming<'_>,
) -> Result<Resolved, StepError> {
    Ok(planned(ctx, idx, cfg, inc)?.resolved)
}

/// The one Decision → [`Resolved`] mapping, plus what [`resolve`]'s apply step needs: the
/// `Kept` fallback for a `Replace` whose old body could not be saved, and the incoming words.
struct Planned {
    resolved: Resolved,
    fallback: Option<Resolved>,
    words: u64,
}

fn planned(
    ctx: &StepCtx<'_>,
    idx: &SupersedeIndex,
    cfg: &SupersedeConfig,
    inc: &Incoming<'_>,
) -> Result<Planned, StepError> {
    let incoming = Side::new(words(inc.body_md), inc.complete, inc.body_md);
    let (resolved, fallback) = match choose(ctx, idx, cfg, inc, &incoming)? {
        None | Some((_, _, Decision::Distinct)) => (Resolved::new_item(), None),
        Some((p, e, Decision::Keep)) => (kept(p, &e), None),
        Some((p, e, Decision::Replace)) => {
            let fallback = kept(p.clone(), &e);
            let r = Resolved {
                path: Some(p),
                action: Action::Replaced,
                access: inc.access.map(|a| a.as_str().to_owned()).or(e.access),
                complete: inc.complete,
            };
            (r, Some(fallback))
        }
    };
    Ok(Planned {
        resolved,
        fallback,
        words: incoming.words,
    })
}

/// Resolves `inc` against the vault (see the module doc). Replaces in place on `Replace`, and
/// finalizes the resolved note's tracker rows. The caller holds `intake::identity`.
pub fn resolve(
    ctx: &mut StepCtx<'_>,
    idx: &SupersedeIndex,
    cfg: &SupersedeConfig,
    inc: &Incoming<'_>,
) -> Result<Resolved, StepError> {
    let Planned {
        mut resolved,
        fallback,
        words: n_words,
    } = planned(ctx, idx, cfg, inc)?;
    if let (Some(p), Some(fallback)) = (resolved.path.clone(), fallback)
        && !replace(ctx, &p, inc, n_words)?
    {
        resolved = fallback;
    }
    debug_assert!(
        resolved.path.is_none() || resolved.path.as_deref() != inc.own_path,
        "supersede resolved an item to its own path"
    );
    if let Some(p) = &resolved.path {
        finalize(ctx, p, &inc.urls, &resolved)?;
    }
    Ok(resolved)
}

fn kept(path: String, e: &Existing) -> Resolved {
    Resolved {
        path: Some(path),
        action: Action::Kept,
        access: e.access.clone(),
        complete: e.complete,
    }
}

/// The note text with its body replaced and the engine-owned keys set.
fn replaced_text(old: &str, inc: &Incoming<'_>, words: u64) -> Result<String, StepError> {
    let doc = FrontmatterDoc::new(old);
    let head_len = old.len() - doc.body().len();
    let mut text = old[..head_len].to_owned();
    text.push('\n');
    text.push_str(inc.body_md.trim());
    text.push('\n');
    let mut doc = FrontmatterDoc::new(text);
    // The new body was never enriched: drop the stamp (and miss count) so the note re-enters
    // the enrich backfill (plan intake-removals-sources-rescan WP-7).
    crate::steps::enrich_stamp::clear(&mut doc)?;
    #[allow(clippy::cast_precision_loss)]
    doc.set("word-count", &JsValue::Num(words as f64))?;
    if let Some(a) = inc.access {
        doc.insert_after("word-count", "access", &JsValue::Str(a.as_str().to_owned()))?;
    }
    match inc.complete {
        Some(c) => {
            let anchor = if doc.get("access")?.is_some() {
                "access"
            } else {
                "word-count"
            };
            doc.insert_after(anchor, "complete", &JsValue::Bool(c))?;
        }
        None => {
            doc.remove("complete")?;
        }
    }
    doc.insert_after(
        "complete",
        "via",
        &JsValue::Str(inc.origin.via().to_owned()),
    )?;
    if let Some(p) = inc.publication
        && publication_blank(&doc)
    {
        // After `author`; `insert_after` appends at the block end when `author` is absent.
        doc.insert_after("author", "publication", &JsValue::Str(p.to_owned()))?;
    }
    Ok(doc.into_text())
}

/// Whether `doc` has no usable `publication`: absent, YAML null, or a blank string (plan
/// intake-auto-enrich WP-4: present-but-empty counts as absent). Any other value is non-empty, and
/// malformed frontmatter is not blank. [`FrontmatterDoc::is_blank`] is the one rule.
pub(crate) fn publication_blank(doc: &FrontmatterDoc) -> bool {
    doc.is_blank("publication").unwrap_or(false)
}

/// Replaces `path`'s body in place (CAS through [`StepCtx::modify`]). `false` when the old text
/// could not be saved first (the replace is aborted).
fn replace(
    ctx: &mut StepCtx<'_>,
    path: &str,
    inc: &Incoming<'_>,
    words: u64,
) -> Result<bool, StepError> {
    // `modify` borrows `ctx` mutably: the closure reaches the state db through its own handle.
    let state = std::sync::Arc::clone(ctx.state);
    let mut save_failed = false;
    ctx.modify(path, |old| {
        let new = replaced_text(old, inc, words)?;
        if new == old {
            return Ok(None);
        }
        let saved = {
            let probe = StateProbe(&state);
            save_old_with(&probe, path, old)
        };
        if let Err(e) = saved {
            tracing::warn!(error = %e, "supersede: saving the old body failed; replace aborted");
            save_failed = true;
            return Ok(None);
        }
        Ok(Some(new))
    })?;
    Ok(!save_failed)
}

/// What [`replace_chosen`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chosen {
    /// The body was replaced and the old text saved.
    Replaced,
    /// `accept` refused the text as it is now: nothing saved or written.
    Declined,
    /// The old text could not be saved: nothing written.
    NotSaved,
}

/// [`replace`] for a note the caller chose, without [`cv_ingest::supersede::decide`] (`cv tracker
/// backfill` fills a stub the engine may keep). `accept` judges the text inside the write's own
/// read-and-compare step, before the old text is saved. An existing `has-body` becomes `true`.
pub(crate) fn replace_chosen(
    ctx: &mut StepCtx<'_>,
    path: &str,
    inc: &Incoming<'_>,
    accept: impl Fn(&str) -> bool,
) -> Result<Chosen, StepError> {
    let state = std::sync::Arc::clone(ctx.state);
    let n_words = words(inc.body_md);
    let mut done = Chosen::Declined;
    ctx.modify(path, |old| {
        done = Chosen::Declined;
        if !accept(old) {
            return Ok(None);
        }
        let mut doc = FrontmatterDoc::new(replaced_text(old, inc, n_words)?);
        if doc.get("has-body")?.is_some() {
            doc.set("has-body", &JsValue::Bool(true))?;
        }
        match save_old_with(&StateProbe(&state), path, old) {
            Ok(true) => {}
            Ok(false) => {
                done = Chosen::NotSaved;
                return Ok(None);
            }
            Err(e) => {
                tracing::warn!(error = %e, "supersede: saving the old body failed; replace aborted");
                done = Chosen::NotSaved;
                return Ok(None);
            }
        }
        done = Chosen::Replaced;
        Ok(Some(doc.into_text()))
    })?;
    Ok(done)
}

/// The state handle `save_old_with` reads the db path from (a `modify` closure cannot borrow
/// the whole `StepCtx`).
struct StateProbe<'a>(&'a std::sync::Mutex<cv_state::StateDb>);

fn save_old_with(s: &StateProbe<'_>, path: &str, text: &str) -> std::io::Result<bool> {
    let db = crate::sync::lock(s.0).path();
    let Some(dir) = db.as_deref().and_then(std::path::Path::parent) else {
        tracing::warn!("supersede: state.db has no path; old body not saved");
        return Ok(false);
    };
    let dir = dir.join("superseded");
    std::fs::create_dir_all(&dir)?;
    let hash = cv_text::url_canon::short_hash(path);
    let ms = chrono::Utc::now().timestamp_millis();
    let file = dir.join(format!("{hash}-{ms}.md"));
    std::fs::write(&file, text)?;
    tracing::info!(path_hash = %hash, bytes = text.len(), "supersede: old body saved");
    Ok(true)
}

/// Writes the resolved evidence to the resolved note's tracker rows (by `note_path`, else by
/// URL), then ticks them only when the resolved body is complete (audit M2).
fn finalize(ctx: &StepCtx<'_>, path: &str, urls: &[String], r: &Resolved) -> Result<(), StepError> {
    let pubs = publication_hosts(
        ctx.config.sources(),
        &crate::learned_hosts::rows(&ctx.state()),
    );
    let mut db = ctx.state();
    let mut rows = db.tracker_items_for_note(path)?;
    if rows.is_empty() {
        let keys: MatchKeys = urls
            .iter()
            .flat_map(|u| value_keys(u, &pubs, None))
            .collect();
        rows = tracker_rows_by_keys(&*db, urls, &keys, &pubs)?;
    }
    finalize_rows(&mut db, rows, r)
}

/// The tracker rows whose match keys ([`row_keys`]) intersect `keys`, the keys of `values` (plan
/// intake-foundations WP-2: the row side is keyed too, not compared by exact URL). Candidates
/// are the rows whose stored `url` is a value or its canonical form, plus those containing a
/// value's [`url_probe`]; each is kept only when its keys intersect. Deduplicated, oldest first
/// per lookup.
pub(crate) fn tracker_rows_by_keys<D: cv_state::IntakeRead + ?Sized>(
    db: &D,
    values: &[String],
    keys: &MatchKeys,
    pubs: &PublicationHosts,
) -> Result<Vec<cv_state::TrackerItem>, StepError> {
    let mut cand = Vec::new();
    for v in values {
        cand.extend(db.tracker_items_for_url(v)?);
        if let Some(c) = cv_text::canonicalize_url(v) {
            cand.extend(db.tracker_items_for_url(&c.canonical)?);
        }
        if let Some(p) = url_probe(v) {
            cand.extend(db.tracker_items_url_containing(&p)?);
        }
    }
    let mut seen = BTreeSet::new();
    cand.retain(|r| {
        seen.insert((
            r.source_kind.clone(),
            r.source_key.clone(),
            r.item_id.clone(),
        )) && cv_ingest::identity::intersects(
            &row_keys(&r.source_kind, &r.url, &r.item_id, pubs),
            keys,
        )
    });
    Ok(cand)
}

/// Finalize's write for an already-resolved row set: every row gets `r`'s `access`/`complete`
/// (else its own) and, in the same transaction, is ticked only when `r.complete == Some(true)`
/// and its status is still open (D-a).
pub(crate) fn finalize_rows(
    db: &mut cv_state::StateDb,
    rows: Vec<cv_state::TrackerItem>,
    r: &Resolved,
) -> Result<(), StepError> {
    for row in rows {
        let access = r.access.clone().or(row.access.clone());
        let ev = cv_state::TrackerEvidence {
            access: access.as_deref(),
            complete: r.complete.or(row.complete),
            full_word_count: row.full_word_count,
        };
        db.finalize_tracker_item(
            &row.source_kind,
            &row.source_key,
            &row.item_id,
            Some(ev),
            r.complete == Some(true),
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "supersede_tests.rs"]
mod tests;
