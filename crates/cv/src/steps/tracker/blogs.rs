//! `track_blogs` (plan `v0-automation-pipelines` WP-8): the blog feed tracker.
//!
//! Per tracked `sources.toml` `[[blog]]` row (not `skip`/`ignore`, method `rss`, http(s) link):
//! one GET of the feed, RSS/Atom parsing ([`cv_ingest::feed`]) and Crucible's post policy
//! ([`cv_ingest::blogs`]: post-id, canon, body mode, podcast vs article). Each post not in the
//! [`SeenSet`] (kind `blog`: `tracker_items` + `ignored_ids` + index `post-id`, plus index
//! `source` = the post URL) is surfaced once:
//!
//! - **automatable** (plan Decisions locked: `body = "full"`, or `auto` with each of the
//!   source's last `[blogs] automatable_window` posts carrying a full body) → a captured blog
//!   note in the `blog` kind's folder (default `{period.day}`), shaped like a filed blog entry,
//!   then linted (the `lint` step in-process) and recorded `Note`. `body = "page"` is automatable
//!   like `full`;
//! - otherwise → one daily intake line ([`super::emit_line_with`]), recorded `Line`.
//!
//! Automatable evidence lives in `tracker_items.full_body` of the source's rows (`source_key` =
//! feed URL): every fetched post gets a row — new posts with their outcome, already-seen posts
//! as `Skipped` — carrying whether it had a full body, so the window survives restarts.
//!
//! Crucible reference: `src/orchestration/utils/blogs.ts` (`fetchBlogFeed`, `parseRssOrAtom`),
//! `feedSources.ts:170-200` (seen-set from `post-id`/`source`), `FeedTrackerWorkflow.ts`.
//! Dropped (Obsidian-induced): `_blog_metadata` notes (no longer written), per-run intake notes.
//!
//! Failures: an invalid row (unsupported method, non-http(s) link) is counted `invalid` and
//! logged; a feed failing (HTTP or parse) is counted `failed`; every feed failing with a service
//! error settles deferred (`StepError::from_fetch`). Outcome vars: `sources`, `new`, `lines`,
//! `notes`, `failed`, `invalid`, `localize_failed`, `probe_failed`, `pages`, `page_failed`
//! (+ `disabled` when `[blogs] enabled = false`).
//! No step params. A full-body captured note is localized inline (remote images → `_MD5`
//! attachments); a localize failure is logged and counted, never fails the capture.
//!
//! Access/completeness (plan `auto-intake-sprint` WP-2): each new `/p/<slug>` post is probed at
//! `/api/v1/posts/<slug>` ([`PROBE_SERVICE`], one bounded batch per feed); the row and the captured
//! note carry `access`/`complete` ([`cv_ingest::access::completeness`]), and a `note` outcome that
//! is complete is recorded done (`status = x`). A probe failure is counted `probe_failed` and the
//! post stays open (`access = unknown`); it never fails the step or holds back the line/note.
//!
//! Post pages (plan `teaser-page-fetch`, D47): under `body = "page"` the body is the feed's content
//! element, as under `auto`. Each new post without one, on the feed's host and free or not probed,
//! has its page fetched ([`PAGE_SERVICE`], one bounded batch per feed, after the probes, one retry
//! of a transient failure). The page's main part ([`cv_ingest::page`]) becomes the post's body
//! before anything else looks at it. A page that cannot be used is counted `page_failed`, leaves
//! the post a line and is not asked again.
//!
//! Backfill (plan `tracker-backfill`, D48): job params switch the step to
//! [`super::backfill`], which fills the older posts of one feed and does nothing else of a run.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Duration;

use cv_actions::pipelines::{BlogCanon, BodyMode, Priority, SourcesConfig};
use cv_actions::{ConfigSet, StepKind};
use cv_ingest::access::{self, Access};
use cv_ingest::blogs::{self as policy, BlogPost};
use cv_ingest::feed::FeedItem;
use cv_protocol::TrackerOutcome;
use cv_providers::web::{FetchError, FetchRequest, Limited, WebClient};
use serde::Serialize;

use super::super::cancel_source::{blog_keys, orphans_pass};
use super::super::file::kind_def;
use super::super::materialize::{join, now};
use super::super::params::{expand_dated, get_str, get_str_list};
use super::super::util::fetch_bounded;
use super::super::web::{client, create_or_found};
use super::super::{StepCtx, StepError, StepModule, StepOutcome, lint, localize};
use super::substack;
use super::{Candidate, SeenSet, backfill, emit_line_with, record_with};
use crate::supersede::{
    self, Action as SupersedeAction, Incoming, Origin, Resolved, SupersedeIndex,
};

/// `tracker_items.source_kind` / `ignored_ids.kind` of blog posts.
pub const KIND: &str = "blog";
/// The index prop carrying a captured note's post id.
pub const PROP: &str = "post-id";
/// Breaker / usage service of feed GETs.
pub const SERVICE: &str = "blog-feed";
/// Breaker / usage service of Substack post probes (plan auto-intake-sprint WP-2).
pub const PROBE_SERVICE: &str = "substack-api";
/// Breaker / usage service of post page GETs (plan teaser-page-fetch).
pub const PAGE_SERVICE: &str = "blog-page";
/// The largest page read.
const PAGE_MAX_BYTES: u64 = 4 << 20;
/// The fewest words a page's main part may have to be a body.
const PAGE_MIN_WORDS: usize = 100;
/// The pause before the one retry when the server names none, and the longest pause.
const PAGE_PAUSE: Duration = Duration::from_secs(1);
const PAGE_PAUSE_MAX: Duration = Duration::from_secs(5);
/// The `kinds.toml` kind a captured post is filed as.
pub const NOTE_KIND: &str = "blog";

/// The `track_blogs` step (no TOML params; unknown keys disarm, I5). The job params of
/// [`backfill::Job`] run the backfill mode instead of a tracker run.
pub(crate) struct TrackBlogs;

impl StepModule for TrackBlogs {
    type Params = ();

    fn hub_only(_: StepKind) -> bool {
        true
    }

    fn service_key(
        kind: cv_actions::StepKind,
        _: &toml::Table,
        _: &cv_actions::ConfigSet,
    ) -> crate::steps::ServiceKey {
        crate::steps::no_static_service(kind)
    }

    fn parse(kind: StepKind, t: &toml::Table, _config: &ConfigSet) -> Result<(), String> {
        super::super::no_params(kind, t)
    }

    fn run((): (), ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        run(ctx)
    }
}

/// `track_blogs` outcome vars.
#[derive(Default, Serialize)]
struct Vars {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    disabled: bool,
    sources: usize,
    new: usize,
    lines: usize,
    notes: usize,
    failed: usize,
    invalid: usize,
    localize_failed: usize,
    probe_failed: usize,
    pages: usize,
    page_failed: usize,
}

fn unquote(v: &str) -> String {
    v.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_owned()
}

fn body_mode(m: BodyMode) -> policy::BodyMode {
    match m {
        BodyMode::Auto | BodyMode::Page => policy::BodyMode::Auto,
        BodyMode::Full => policy::BodyMode::Full,
        BodyMode::Snippet => policy::BodyMode::Snippet,
    }
}

/// One tracked feed: a publication record's feed with the record's feed settings (plan
/// sources-publication-model WP-2; the tracker `source_key` stays the feed link).
#[derive(Debug, Clone)]
pub(crate) struct BlogSource {
    pub(super) name: String,
    link: String,
    method: String,
    tags: Vec<String>,
    priority: Priority,
    canon: BlogCanon,
    pub(super) body: BodyMode,
    paywall_markers: Vec<String>,
    publication: String,
}

impl BlogSource {
    pub(super) fn publication(&self) -> &str {
        &self.publication
    }

    /// The tracker `source_key`: the feed link.
    pub(super) fn key(&self) -> &str {
        self.link.trim()
    }

    /// The posts of parsed feed `items` under this source's canon and body mode. An item without
    /// a URL yields none, so pair a post with its item by passing one item at a time.
    pub(super) fn posts(&self, items: &[FeedItem]) -> Vec<BlogPost> {
        policy::posts_from_feed(items, self.canon.method(), body_mode(self.body))
    }
}

/// The word count of a post's body (`None`: no body).
pub(super) fn body_words(post: &BlogPost) -> Option<i64> {
    post.body_html
        .as_deref()
        .map(|h| i64::try_from(cv_ingest::word_count(h)).unwrap_or(i64::MAX))
}

/// The configured feeds as the tracker sorts them.
pub(super) struct Sources {
    /// The feeds a run fetches.
    pub(super) rows: Vec<BlogSource>,
    /// Feeds of `skip`/`ignore` records.
    pub(super) excluded: usize,
    /// Feeds with an unsupported method or link (each logged).
    pub(super) invalid: usize,
}

/// Which configured feeds a run fetches (shared with the tracker seed).
pub(super) fn tracked_sources(ctx: &StepCtx<'_>) -> Sources {
    sources_of(ctx.config)
}

/// [`tracked_sources`] of a config.
pub(super) fn sources_of(config: &ConfigSet) -> Sources {
    let mut s = Sources {
        rows: Vec::new(),
        excluded: 0,
        invalid: 0,
    };
    for r in blog_rows(config.sources()) {
        if r.priority.is_excluded() {
            s.excluded += 1;
        } else if let Err(e) = row_is_valid(&r) {
            s.invalid += 1;
            tracing::warn!(source = %r.name, error = %e, "track_blogs: invalid row skipped");
        } else {
            s.rows.push(r);
        }
    }
    s
}

/// GETs every feed of `rows` (bounded); results in row order.
pub(super) fn fetch_feeds(
    rows: &[BlogSource],
) -> Result<Vec<Result<String, FetchError>>, StepError> {
    let c = client()?;
    fetch_bounded(
        rows.iter().map(|r| r.key().to_owned()).collect(),
        |u| async move { c.get_text(SERVICE, &u).await },
    )
}

/// The canonical-identity index of the seen check (plan auto-intake-sprint WP-3); empty when it
/// cannot be built.
pub(super) fn identity_index(ctx: &StepCtx<'_>) -> SupersedeIndex {
    SupersedeIndex::build(ctx).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "track_blogs: supersede index unavailable");
        SupersedeIndex::default()
    })
}

/// Whether `post` was already surfaced: its id or URL id is in the seen-set (which holds every
/// recorded post id), or a note has its canonical identity.
pub(super) fn is_seen(seen: &SeenSet, sidx: &SupersedeIndex, post: &BlogPost) -> bool {
    seen.contains(&post.post_id) || seen.contains(&post.url_id) || sidx.has_identity(&post.url)
}

/// One [`BlogSource`] per feed of every publication record, in record order.
fn blog_rows(sources: &SourcesConfig) -> Vec<BlogSource> {
    sources
        .feeds()
        .map(|(link, p)| BlogSource {
            name: p.name.clone(),
            link: link.to_owned(),
            method: p.method().to_owned(),
            tags: p.tags.clone(),
            priority: p.priority(),
            canon: p.canon(),
            body: p.body(),
            paywall_markers: p.paywall_markers.clone(),
            publication: p.publication().to_owned(),
        })
        .collect()
}

fn row_is_valid(r: &BlogSource) -> Result<(), String> {
    if !r.method.trim().eq_ignore_ascii_case("rss") {
        return Err(format!("unsupported method {:?}", r.method));
    }
    let l = r.link.trim();
    if cv_text::canonicalize_url(l).is_none() {
        return Err("link is not an http(s) URL".into());
    }
    Ok(())
}

/// Whether the source is automatable for its next post: `full` and `page` always; `auto` when the last
/// `window` evidence entries (oldest → newest) are all full bodies.
fn automatable(mode: BodyMode, evidence: &VecDeque<bool>, window: usize) -> bool {
    match mode {
        BodyMode::Full | BodyMode::Page => true,
        BodyMode::Snippet => false,
        BodyMode::Auto => {
            evidence.len() >= window && evidence.iter().rev().take(window).all(|b| *b)
        }
    }
}

/// The captured note's folder (the `blog` kind's `folder`, default `{period.day}`) and tags.
/// `{period.P}` in the folder is taken at `date` (`None`: today).
pub(super) fn note_target(
    ctx: &StepCtx<'_>,
    row: &BlogSource,
    date: Option<chrono::NaiveDate>,
) -> Result<(String, Vec<String>), StepError> {
    let (folder, mut tags) = match kind_def(ctx.config, NOTE_KIND) {
        Ok(def) => (
            get_str(def, "folder")
                .map_err(StepError::failed)?
                .unwrap_or_else(|| "{period.day}".into()),
            get_str_list(def, "tags").map_err(StepError::failed)?,
        ),
        Err(_) => ("{period.day}".into(), vec![NOTE_KIND.to_owned()]),
    };
    if tags.is_empty() {
        tags.push(NOTE_KIND.into());
    }
    for t in cv_text::template::normalize_tags(&row.tags) {
        if !tags.contains(&t) {
            tags.push(t);
        }
    }
    Ok((expand_dated(ctx, &folder, date)?, tags))
}

/// Whether the note at `path` is this post's captured note.
fn is_post_note(ctx: &StepCtx<'_>, path: &str, post: &BlogPost) -> Result<Option<bool>, StepError> {
    Ok(ctx.read(path)?.map(|(b, _)| {
        let t = String::from_utf8_lossy(&b);
        t.lines().any(|l| {
            l.strip_prefix("post-id:")
                .is_some_and(|v| unquote(v) == post.post_id)
        })
    }))
}

/// The path for `post`'s note in `folder`: `<name>.md` (the title filename), or
/// `<name> <hash>.md` when another note holds the name (deterministic, so re-runs stay
/// idempotent). `(path, exists)`.
fn note_path(
    ctx: &StepCtx<'_>,
    folder: &str,
    post: &BlogPost,
) -> Result<(String, bool), StepError> {
    let slug = policy::note_name(post);
    let first = join(folder, &format!("{slug}.md"));
    match is_post_note(ctx, &first, post)? {
        None => Ok((first, false)),
        Some(true) => Ok((first, true)),
        Some(false) => {
            let alt = join(
                folder,
                &format!(
                    "{slug} {}.md",
                    cv_text::url_canon::short_hash(&post.post_id)
                ),
            );
            let exists = is_post_note(ctx, &alt, post)?.is_some();
            Ok((alt, exists))
        }
    }
}

/// Writes (or recovers) `post`'s captured note and lints it. Returns whether it was written,
/// and the note's vault-relative path.
fn write_note(
    ctx: &mut StepCtx<'_>,
    row: &BlogSource,
    post: &BlogPost,
    ev: &Evidence,
    out_paths: &mut Vec<String>,
    localize_failed: &mut usize,
) -> Result<(bool, String), StepError> {
    let (folder, tags) = note_target(ctx, row, None)?;
    let (path, exists) = note_path(ctx, &folder, post)?;
    if exists {
        return Ok((false, path));
    }
    if !create_note(ctx, row, post, ev, &tags, &path)? {
        return Ok((false, path));
    }
    out_paths.push(path.clone());
    if let Err(e) = localize_note(ctx, &path) {
        *localize_failed += 1;
        tracing::warn!(path = %path, error = %e, "track_blogs: inline localize failed");
    }
    lint_note(ctx, &path)?;
    // The note is in its final form; its stages are admitted by the caller once its row is
    // recorded (plan intake-stage-jobs WP-4).
    #[cfg(test)]
    if super::hook::fail_now() {
        return Err(StepError::failed("injected failure after note write"));
    }
    Ok((true, path))
}

/// Creates `post`'s captured note at `path`; `false` when a file is there already.
pub(super) fn create_note(
    ctx: &mut StepCtx<'_>,
    row: &BlogSource,
    post: &BlogPost,
    ev: &Evidence,
    tags: &[String],
    path: &str,
) -> Result<bool, StepError> {
    let created = now().format("%Y-%m-%d").to_string();
    let text = policy::captured_note(
        post,
        tags,
        &created,
        ev.access,
        ev.complete,
        Some(row.publication()),
    );
    // Per-publication recurring lines (plan intake-removals-sources-rescan WP-5): learned once
    // per `post-id` from the body before enrich; recurring head/tail lines go to the fold.
    let text = super::super::reconcile_boilerplate::learn_and_fold_rss(
        ctx,
        &row.name,
        row.publication(),
        &post.post_id,
        &text,
    )?;
    create_or_found(ctx, path, text.into_bytes())
}

/// Inline localize (plan usability-sprint-captures-links WP-1): remote images become local `_MD5`
/// attachments now; a failure leaves the remote refs and never fails the capture.
pub(super) fn localize_note(ctx: &mut StepCtx<'_>, path: &str) -> Result<StepOutcome, StepError> {
    localize::run(
        &localize::Params::note(path.to_owned(), &ctx.config.vault().remote_media),
        ctx,
    )
}

/// The `lint` step on a captured note.
pub(super) fn lint_note(ctx: &mut StepCtx<'_>, path: &str) -> Result<(), StepError> {
    let kind = kind_def(ctx.config, NOTE_KIND)
        .is_ok()
        .then(|| NOTE_KIND.to_owned());
    lint::run(&lint::Params::note(path.to_owned(), kind), ctx)?;
    Ok(())
}

/// A probe's result: `Some((access, full words))`, or `None` when it failed (error, non-200,
/// unparseable body).
pub(super) type Probe = Option<(Access, Option<u32>)>;

/// Whether `post` is neither recorded nor `seen`: the posts a run probes and fetches pages for.
fn is_new(
    ctx: &StepCtx<'_>,
    key: &str,
    post: &BlogPost,
    seen: impl Fn(&BlogPost) -> bool,
) -> Result<bool, StepError> {
    let recorded = ctx
        .state()
        .tracker_item(KIND, key, &post.post_id)
        .map_err(|e| StepError::failed(format!("state: {e}")))?
        .is_some();
    Ok(!recorded && !seen(post))
}

/// Probes, in one bounded batch (`fetch_bounded`, as for feeds), every `/p/<slug>` post of a
/// feed that is neither recorded nor `seen` (plan auto-intake-sprint WP-2). Keyed by post id;
/// posts without a probe URL are absent. A failure is a `None` value, never an error.
fn probe_new_posts(
    ctx: &StepCtx<'_>,
    posts: &[BlogPost],
    key: &str,
    seen: impl Fn(&BlogPost) -> bool,
) -> Result<HashMap<String, Probe>, StepError> {
    let mut chosen = Vec::new();
    for p in posts {
        if substack::probe_url(&p.url).is_some() && is_new(ctx, key, p, &seen)? {
            chosen.push(p);
        }
    }
    probe_posts(chosen)
}

/// Probes, in one bounded batch, every `/p/<slug>` post of `posts`. Keyed by post id; posts
/// without a probe URL are absent. A failure is a `None` value, never an error.
pub(super) fn probe_posts<'p>(
    posts: impl IntoIterator<Item = &'p BlogPost>,
) -> Result<HashMap<String, Probe>, StepError> {
    let targets: Vec<(String, String)> = posts
        .into_iter()
        .filter_map(|p| Some((p.post_id.clone(), substack::probe_url(&p.url)?)))
        .collect();
    if targets.is_empty() {
        return Ok(HashMap::new());
    }
    let c = client()?;
    let bodies = fetch_bounded(
        targets.iter().map(|(_, u)| u.clone()).collect(),
        |u| async move { c.get_text(PROBE_SERVICE, &u).await },
    )?;
    Ok(targets
        .into_iter()
        .zip(bodies)
        .map(|((id, u), body)| {
            let probe = match body {
                Ok(b) => substack::parse_post_meta(&b)
                    .map(|(aud, wc)| (Access::from_substack_audience(&aud), wc)),
                Err(e) => {
                    tracing::warn!(url = %u, error = %e, "track_blogs: post probe failed");
                    None
                }
            };
            (id, probe)
        })
        .collect())
}

/// Whether two addresses are on one host, a leading `www.` and ASCII case ignored. Ports are not
/// compared. An address without a host is on none.
pub(super) fn same_site(a: &str, b: &str) -> bool {
    let host = |u: &str| {
        let u = url::Url::parse(u.trim()).ok()?;
        let h = u.host_str()?.to_ascii_lowercase();
        Some(h.strip_prefix("www.").map(str::to_owned).unwrap_or(h))
    };
    host(a).is_some_and(|h| host(b) == Some(h))
}

/// `Some` for a `Content-Type` that is an HTML page.
fn html_type(ctype: &str) -> Option<()> {
    let t = ctype.split(';').next().unwrap_or("").trim();
    (t.eq_ignore_ascii_case("text/html") || t.eq_ignore_ascii_case("application/xhtml+xml"))
        .then_some(())
}

/// GETs a post's page; a transient failure is retried once after a short pause.
async fn get_page(c: &WebClient, url: &str) -> Result<Limited<()>, FetchError> {
    let once = || {
        c.fetch_limited(
            FetchRequest::get(PAGE_SERVICE, url),
            PAGE_MAX_BYTES,
            html_type,
        )
    };
    match once().await {
        Err(FetchError::Transient { retry_after, .. }) => {
            tokio::time::sleep(retry_after.unwrap_or(PAGE_PAUSE).min(PAGE_PAUSE_MAX)).await;
            once().await
        }
        answer => answer,
    }
}

/// The main part of the page `answer` for `url`, its addresses made absolute against the address
/// it was served from; else why the page cannot be used.
fn page_part(url: &str, answer: Result<Limited<()>, FetchError>) -> Result<String, String> {
    let (bytes, final_url) = match answer {
        Ok(Limited::Body(bytes, (), final_url)) => (bytes, final_url),
        Ok(Limited::Rejected) => return Err("not an HTML page".into()),
        Err(e) => return Err(e.to_string()),
    };
    if !same_site(&final_url, url) {
        return Err("redirected to another host".into());
    }
    let html = String::from_utf8(bytes).map_err(|_| "page is not UTF-8")?;
    let base = url::Url::parse(&final_url).map_err(|e| format!("final address: {e}"))?;
    cv_ingest::page::main_part(&html, |v| {
        if v.is_empty() {
            return None;
        }
        base.join(v).ok().map(String::from)
    })
    .ok_or_else(|| "no single main part".into())
}

/// Under `body = "page"`, fills the body of each new post of a feed that has none from its page:
/// posts on the feed's host that are free or not probed ([`fill_pages`]).
fn fetch_new_pages(
    ctx: &StepCtx<'_>,
    row: &BlogSource,
    posts: &mut [BlogPost],
    probes: &HashMap<String, Probe>,
    seen: impl Fn(&BlogPost) -> bool,
) -> Result<(usize, usize), StepError> {
    if row.body != BodyMode::Page {
        return Ok((0, 0));
    }
    let mut chosen = Vec::new();
    for p in posts.iter_mut() {
        let public = matches!(probes.get(&p.post_id), None | Some(Some((Access::Free, _))));
        if p.body_html.is_none()
            && public
            && same_site(&p.url, row.key())
            && is_new(ctx, row.key(), p, &seen)?
        {
            chosen.push(p);
        }
    }
    fill_pages(chosen)
}

/// Fills the body of each post of `chosen` from its page, in one bounded batch with one request
/// per address. Returns how many posts got a body and how many still have none. A failure is
/// logged, never an error.
pub(super) fn fill_pages(chosen: Vec<&mut BlogPost>) -> Result<(usize, usize), StepError> {
    if chosen.is_empty() {
        return Ok((0, 0));
    }
    let urls: Vec<String> = chosen
        .iter()
        .map(|p| p.url.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let c = client()?;
    let answers = fetch_bounded(urls.clone(), |u| async move { get_page(c, &u).await })?;
    let parts: HashMap<String, Result<String, String>> = urls
        .into_iter()
        .zip(answers)
        .map(|(u, a)| {
            let part = page_part(&u, a);
            (u, part)
        })
        .collect();
    let (mut filled, mut failed) = (0, 0);
    for p in chosen {
        let part = match parts.get(&p.url) {
            Some(Ok(part)) => {
                let words = cv_ingest::word_count(part);
                if words >= PAGE_MIN_WORDS && words > cv_ingest::word_count(&p.summary_html) {
                    Ok(part)
                } else {
                    Err("main part too short")
                }
            }
            Some(Err(e)) => Err(e.as_str()),
            None => Err("not fetched"),
        };
        match part {
            Ok(part) => {
                p.body_html = Some(part.clone());
                filled += 1;
            }
            Err(cause) => {
                failed += 1;
                tracing::warn!(url = %p.url, error = %cause, "track_blogs: post page failed");
            }
        }
    }
    Ok((filled, failed))
}

/// A new post's access/completeness evidence.
pub(super) struct Evidence {
    pub(super) access: Option<Access>,
    pub(super) complete: Option<bool>,
    pub(super) full_words: Option<u32>,
    probe_failed: bool,
}

/// The evidence of `post` from its probe (`None` = not probed) and the row's paywall markers.
pub(super) fn evidence_for(
    post: &BlogPost,
    probe: Option<&Probe>,
    row: &BlogSource,
    complete_percent: u32,
) -> Evidence {
    let (access, full_words, probe_failed) = match probe {
        None => (None, None, false),
        Some(None) => (Some(Access::Unknown), None, true),
        Some(Some((a, wc))) => (Some(*a), *wc, false),
    };
    let delivered = post.body_html.as_deref().map_or(0, |h| {
        u32::try_from(cv_ingest::word_count(h)).unwrap_or(u32::MAX)
    });
    let marker = post.body_html.as_deref().is_some_and(|h| {
        access::marker_hit(&cv_ingest::html::html_to_text(h), &row.paywall_markers)
    });
    Evidence {
        access,
        complete: access::completeness(
            access,
            delivered,
            full_words,
            post.has_body(),
            marker,
            complete_percent,
        ),
        full_words,
        probe_failed,
    }
}

/// Runs the supersede engine for a feed post whose identity matches an existing note (origin
/// `Tracker`, no own path). The post was not probed (identity-matched posts are filtered out of
/// the probe batch), so a probeable post's incoming `complete` is only ever `false` (marker or
/// no body), never an unverified `true`.
fn supersede_existing(
    ctx: &mut StepCtx<'_>,
    sidx: &SupersedeIndex,
    cfg: &cv_actions::pipelines::SupersedeConfig,
    row: &BlogSource,
    key: &str,
    post: &BlogPost,
    complete_percent: u32,
) -> Result<Resolved, StepError> {
    let ev = evidence_for(post, None, row, complete_percent);
    let complete = if substack::probe_url(&post.url).is_some() {
        ev.complete.filter(|c| !*c)
    } else {
        ev.complete
    };
    resolve_post(ctx, sidx, cfg, row, key, post, None, complete)
}

/// Runs the supersede engine for a **new** feed post before its note is written (plan
/// sources-publication-model WP-3): identity first, then containment, so a post whose mail copy
/// is already a note merges into it instead of writing a second note. The post went through the
/// probe batch, so its evidence (`ev`) is the probed one and its `complete` may be `true`.
fn supersede_new(
    ctx: &mut StepCtx<'_>,
    sidx: &SupersedeIndex,
    cfg: &cv_actions::pipelines::SupersedeConfig,
    row: &BlogSource,
    key: &str,
    post: &BlogPost,
    ev: &Evidence,
) -> Result<Resolved, StepError> {
    resolve_post(ctx, sidx, cfg, row, key, post, ev.access, ev.complete)
}

#[allow(clippy::too_many_arguments)]
fn resolve_post(
    ctx: &mut StepCtx<'_>,
    sidx: &SupersedeIndex,
    cfg: &cv_actions::pipelines::SupersedeConfig,
    row: &BlogSource,
    key: &str,
    post: &BlogPost,
    access: Option<Access>,
    complete: Option<bool>,
) -> Result<Resolved, StepError> {
    let body_md = body_markdown(post);
    let inc = incoming(row, key, post, &body_md, access, complete);
    supersede::resolve(ctx, sidx, cfg, &inc)
}

/// The post's body as markdown (empty without one).
pub(super) fn body_markdown(post: &BlogPost) -> String {
    post.body_html
        .as_deref()
        .map(cv_ingest::html_to_markdown)
        .unwrap_or_default()
}

/// The publish date: the `YYYY-MM-DD` prefix of `published`, if it is one.
pub(super) fn publish_date(post: &BlogPost) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(post.published.get(..10)?, "%Y-%m-%d").ok()
}

/// The supersede engine's view of a feed post.
pub(super) fn incoming<'a>(
    row: &'a BlogSource,
    key: &'a str,
    post: &BlogPost,
    body_md: &'a str,
    access: Option<Access>,
    complete: Option<bool>,
) -> Incoming<'a> {
    Incoming {
        own_path: None,
        urls: vec![post.url.clone()],
        source: Some((KIND, key)),
        authors: post.authors.clone(),
        host: None,
        published: publish_date(post),
        body_md,
        access,
        complete,
        publication: Some(row.publication()),
        origin: Origin::Tracker,
    }
}

/// Executes the step.
pub(crate) fn run(ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
    // Before anything of a tracker run: a backfill does none of its upkeep.
    if let Some(job) = backfill::Job::from_params(ctx.params).map_err(StepError::failed)? {
        return backfill::run(ctx, &job);
    }
    let mut out = StepOutcome::default();
    // First, so every path below (disabled, all-failed deferral) runs it: DB-only.
    orphans_pass(ctx, KIND, &blog_keys(ctx.config));
    let cfg = ctx.config.pipelines().blogs.clone();
    if !cfg.enabled {
        out.set_vars(&Vars {
            disabled: true,
            ..Vars::default()
        });
        return Ok(out);
    }
    let window = usize::try_from(cfg.automatable_window.max(1)).unwrap_or(usize::MAX);
    let Sources { rows, invalid, .. } = tracked_sources(ctx);
    let mut seen = SeenSet::load(ctx, KIND, PROP, |_| BTreeSet::new())?;
    super::heal_source_names(ctx, KIND, rows.iter().map(|r| (r.key(), r.name.as_str())))?;
    // Canonical identity seen-check (plan auto-intake-sprint WP-3): an index note whose
    // canonicalized `source`/`post-id` matches the post URL. Built once per run.
    let sidx = identity_index(ctx);
    let sup_cfg = ctx.config.pipelines().supersede.clone();
    let source_seen = |url: &str| sidx.has_identity(url);

    let bodies = fetch_feeds(&rows)?;

    let (mut new, mut lines, mut notes, mut failed, mut localize_failed) = (0, 0, 0, 0, 0);
    let mut probe_failed = 0;
    let (mut pages, mut page_failed) = (0, 0);
    let mut deferred = None;
    for (row, body) in rows.iter().zip(bodies) {
        let xml = match body {
            Ok(x) => x,
            Err(e) => {
                failed += 1;
                tracing::warn!(source = %row.name, error = %e, "track_blogs: feed failed");
                let d = StepError::from_fetch(&e);
                if matches!(d, StepError::Deferred { .. }) && deferred.is_none() {
                    deferred = Some(d);
                }
                continue;
            }
        };
        let items = match cv_ingest::parse_feed(&xml) {
            Ok(v) => v,
            Err(e) => {
                failed += 1;
                tracing::warn!(source = %row.name, error = %e, "track_blogs: feed unparseable");
                continue;
            }
        };
        let key = row.key().to_owned();
        let mut posts = row.posts(&items);
        // Stored evidence, oldest → newest.
        let mut evidence: VecDeque<bool> = ctx
            .state()
            .tracker_items_for_source(KIND, &key, window.saturating_mul(4).max(64))
            .map_err(|e| StepError::failed(format!("state: {e}")))?
            .into_iter()
            .rev()
            .filter_map(|r| r.full_body)
            .collect();
        let probes = probe_new_posts(ctx, &posts, &key, |p| is_seen(&seen, &sidx, p))?;
        let (got, missed) =
            fetch_new_pages(ctx, row, &mut posts, &probes, |p| is_seen(&seen, &sidx, p))?;
        pages += got;
        page_failed += missed;
        // Feeds list newest first; surface oldest first.
        for post in posts.into_iter().rev() {
            let mut cand = Candidate {
                source_kind: KIND.into(),
                source_key: key.clone(),
                source_name: row.name.clone(),
                item_id: post.post_id.clone(),
                title: post.title.clone(),
                url: post.url.clone(),
                duration_s: None,
                word_count: body_words(&post),
                access: None,
                complete: None,
                full_word_count: None,
            };
            let full = Some(post.has_body());
            // Plan intake-foundations WP-3: every observed item (seen or new) may prove its link
            // host for this feed's publication under the ownership rule; only a real `<link>` is
            // evidence (a GUID fallback proves nothing).
            crate::learned_hosts::observe_feed_item(
                &mut ctx.state(),
                ctx.config.sources(),
                &key,
                if post.has_link { &post.url } else { "" },
                crate::now_ms(),
            );
            let recorded = ctx
                .state()
                .tracker_item(KIND, &key, &post.post_id)
                .map_err(|e| StepError::failed(format!("state: {e}")))?
                .is_some();
            if recorded {
                // Length backfill for rows recorded before v7: the store fills only a NULL
                // `word_count` of a `line`/`note` row (plan intake-type-column-length-backfill).
                if let Some(wc) = cand.word_count {
                    ctx.state()
                        .fill_tracker_word_count(KIND, &key, &post.post_id, wc)
                        .map_err(|e| StepError::failed(format!("state: {e}")))?;
                }
                continue;
            }
            let already = is_seen(&seen, &sidx, &post);
            let auto = automatable(row.body, &evidence, window) && post.has_body();
            if already {
                // Replay: this run's own captured note (crash between write and record).
                let mut outcome = TrackerOutcome::Skipped;
                let mut path = None;
                let mut replaced = None;
                // Identity match (plan auto-intake-sprint WP-3): the supersede engine decides
                // keep vs replace-in-place; the row carries the resolved body's evidence.
                if source_seen(&post.url) {
                    let r = supersede_existing(
                        ctx,
                        &sidx,
                        &sup_cfg,
                        row,
                        &key,
                        &post,
                        cfg.complete_percent,
                    )?;
                    cand.access = r.access.clone();
                    cand.complete = r.complete;
                    if r.action == SupersedeAction::Replaced {
                        outcome = TrackerOutcome::Note;
                        path.clone_from(&r.path);
                        replaced.clone_from(&r.path);
                        if let Some(p) = &r.path {
                            out.output_paths.push(p.clone());
                            if let Err(e) = localize::run(
                                &localize::Params::note(
                                    p.clone(),
                                    &ctx.config.vault().remote_media,
                                ),
                                ctx,
                            ) {
                                localize_failed += 1;
                                tracing::warn!(path = %p, error = %e, "track_blogs: inline localize failed");
                            }
                        }
                    }
                }
                // A `page` post's note was written from its page, which a seen post does not
                // fetch again.
                if path.is_none() && (auto || row.body == BodyMode::Page) {
                    let (folder, _) = note_target(ctx, row, None)?;
                    let (p, exists) = note_path(ctx, &folder, &post)?;
                    if exists {
                        outcome = TrackerOutcome::Note;
                        path = Some(p);
                    }
                }
                // In-place replacement: admit the survivor's stages whatever its date, unless the
                // row is above its publication's tier (closed as not purchased; plan WP-6).
                let inserted =
                    record_with(ctx, &cand, outcome, full, None, path, replaced.as_deref())?;
                // Ticked only on the resolved body's predicate (audit M2), never on a match alone.
                if inserted && outcome == TrackerOutcome::Note && cand.complete == Some(true) {
                    ctx.state()
                        .finalize_tracker_item(KIND, &key, &post.post_id, None, true)?;
                }
                evidence.push_back(post.has_body());
                continue;
            }
            new += 1;
            seen.insert(&post.post_id);
            let ev = evidence_for(&post, probes.get(&post.post_id), row, cfg.complete_percent);
            probe_failed += usize::from(ev.probe_failed);
            cand.access = ev.access.map(|a| a.as_str().to_owned());
            cand.complete = ev.complete;
            cand.full_word_count = ev.full_words.map(i64::from);
            if auto {
                // A new post resolves before it is written (plan sources-publication-model
                // WP-3): a match records against the existing note and writes nothing.
                let r = supersede_new(ctx, &sidx, &sup_cfg, row, &key, &post, &ev)?;
                if let Some(p) = r.path.clone() {
                    cand.access = r.access.clone();
                    cand.complete = r.complete;
                    if r.action == SupersedeAction::Replaced {
                        out.output_paths.push(p.clone());
                        if let Err(e) = localize::run(
                            &localize::Params::note(p.clone(), &ctx.config.vault().remote_media),
                            ctx,
                        ) {
                            localize_failed += 1;
                            tracing::warn!(path = %p, error = %e, "track_blogs: inline localize failed");
                        }
                    }
                    let score = super::score_item(ctx, &cand);
                    let inserted = record_with(
                        ctx,
                        &cand,
                        TrackerOutcome::Note,
                        full,
                        score,
                        Some(p.clone()),
                        (r.action == SupersedeAction::Replaced).then_some(p.as_str()),
                    )?;
                    // Ticked only on the resolved body's predicate (audit M2).
                    if inserted && cand.complete == Some(true) {
                        ctx.state()
                            .finalize_tracker_item(KIND, &key, &post.post_id, None, true)?;
                    }
                    evidence.push_back(post.has_body());
                    continue;
                }
                let (written, path) = write_note(
                    ctx,
                    row,
                    &post,
                    &ev,
                    &mut out.output_paths,
                    &mut localize_failed,
                )?;
                if written {
                    notes += 1;
                }
                let score = super::score_item(ctx, &cand);
                let inserted = record_with(
                    ctx,
                    &cand,
                    TrackerOutcome::Note,
                    full,
                    score,
                    Some(path.clone()),
                    written.then_some(path.as_str()),
                )?;
                // Auto-done when complete (plan auto-intake-sprint Decisions locked).
                if inserted && ev.complete == Some(true) {
                    ctx.state()
                        .finalize_tracker_item(KIND, &key, &post.post_id, None, true)?;
                }
            } else if emit_line_with(ctx, &cand, full, &mut out.output_paths)?
                != super::Emitted::AlreadyRecorded
            {
                // The line's recording closed it when it is above its publication's tier.
                lines += 1;
            }
            evidence.push_back(post.has_body());
        }
    }
    if !rows.is_empty()
        && failed == rows.len()
        && let Some(d) = deferred
    {
        return Err(d);
    }
    out.output_paths.sort();
    out.output_paths.dedup();
    out.set_vars(&Vars {
        disabled: false,
        sources: rows.len(),
        new,
        lines,
        notes,
        failed,
        invalid,
        localize_failed,
        probe_failed,
        pages,
        page_failed,
    });
    Ok(out)
}

#[cfg(test)]
#[path = "blogs_tests.rs"]
mod tests;
