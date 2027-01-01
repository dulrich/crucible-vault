//! `cv tracker backfill` (plan `tracker-backfill`, D48): the older posts of one feed that were
//! recorded `skipped` get their text, as a new note in the folder of their publish date or by
//! filling a stub in place. Job params switch `track_blogs` here; nothing of a tracker run's
//! upkeep happens.
//!
//! Selection comes first and writes nothing, so a dry run's counts are those of the real run.
//! Applying goes item by item in a fixed order: mark the row, write the note (then images and
//! lint), admit the note's stages, and last promote the row. The mark makes an interrupted item
//! visible to a later run, which takes it up where its note stands. Admission comes before the
//! promotion because a filled stub can lie outside the convergence sweep's window, so a stop
//! between the two must lead to another admission.

use std::collections::HashSet;

use cv_actions::pipelines::BodyMode;
use cv_actions::{ConfigSet, StepKind};
use cv_ingest::access::Access;
use cv_ingest::blogs::{self as policy, BlogPost};
use cv_ingest::identity::{MatchKeys, intersects, value_keys};
use cv_note::FrontmatterDoc;
use cv_protocol::TrackerOutcome;
use cv_state::{BACKFILL_MARK, TrackerPromotion};
use cv_text::url_canon::{canonical_bare_host, short_hash};
use serde::Serialize;
use serde_json::{Map, Value};

use super::super::intake_admit::admit_or_log;
use super::super::materialize::join;
use super::super::{StepCtx, StepError, StepOutcome};
use super::blogs::{
    BlogSource, Evidence, KIND, body_markdown, create_note, evidence_for, fetch_feeds, fill_pages,
    incoming, lint_note, localize_note, note_target, probe_posts, publish_date, same_site,
    sources_of,
};
use super::hook_point;
use crate::supersede::{self, Chosen, SupersedeIndex};

/// The action a backfill runs as.
pub(crate) const ACTION: &str = "track-blogs";
/// A note with this many words below its frontmatter has the text.
const FULL_WORDS: u64 = 100;
/// Notes under this folder are never written.
const METADATA: &str = "_blog_metadata";

/// The job params of a backfill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    /// The feed address.
    pub(crate) source: String,
    /// Write; else a dry run.
    pub(crate) apply: bool,
}

impl Job {
    /// `backfill` (feed address) and `apply` (bool, default false). `None` without either key:
    /// an ordinary tracker run. Anything else beside them is refused.
    pub(crate) fn from_params(params: &Map<String, Value>) -> Result<Option<Self>, String> {
        let (source, apply) = (params.get("backfill"), params.get("apply"));
        if source.is_none() && apply.is_none() {
            return Ok(None);
        }
        let Some(source) = source else {
            return Err("apply needs backfill".into());
        };
        if params.keys().any(|k| k != "backfill" && k != "apply") {
            return Err("backfill takes no param beside backfill and apply".into());
        }
        let source = match source.as_str() {
            Some(s) if !s.trim().is_empty() => s.to_owned(),
            _ => return Err("backfill must be a feed address".into()),
        };
        let apply = match apply {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("apply must be true or false".into()),
        };
        Ok(Some(Self { source, apply }))
    }
}

/// The job params of a backfill of `source`, as [`Job::from_params`] reads them.
pub(crate) fn insert_params(params: &mut Map<String, Value>, source: &str, apply: bool) {
    params.insert("backfill".into(), Value::String(source.to_owned()));
    params.insert("apply".into(), Value::Bool(apply));
}

/// Whether a backfill of `source` may be queued: the configured `track-blogs` action is exactly
/// one `track_blogs` step, and [`source_row`] accepts the source. Errors name no address.
pub(crate) fn check_request(config: &ConfigSet, source: &str) -> Result<(), String> {
    let action = config
        .armed(ACTION)
        .ok_or_else(|| format!("action {ACTION:?} is missing or disarmed"))?;
    if !matches!(action.steps.as_slice(), [s] if s.kind == StepKind::TrackBlogs) {
        return Err(format!(
            "action {ACTION:?} must be exactly one track_blogs step"
        ));
    }
    source_row(config, source).map(|_| ())
}

/// The configured feed `source` a backfill may read: its `body` is `page` or `full`. Errors name
/// no address.
pub(crate) fn source_row(config: &ConfigSet, source: &str) -> Result<BlogSource, String> {
    if !config.pipelines().blogs.enabled {
        return Err("the blog tracker is disabled".into());
    }
    let row = sources_of(config)
        .rows
        .into_iter()
        .find(|r| r.key() == source)
        .ok_or_else(|| "no configured feed has this address".to_owned())?;
    if !matches!(row.body, BodyMode::Page | BodyMode::Full) {
        return Err("only a feed with body \"page\" or \"full\" can be backfilled".into());
    }
    Ok(row)
}

/// A note that answers to a post's address.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Match {
    path: String,
    /// It has the text.
    full: bool,
    /// Words below the frontmatter.
    words: u64,
}

/// What selection knows of a listed post's row.
#[derive(Debug, Clone, Copy)]
struct Row {
    skipped: bool,
    status: Option<char>,
}

/// What a listed post needs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Class {
    Unrecorded,
    OtherOutcome,
    Ignored,
    Present,
    /// A marked row whose note has the text: finish it.
    Finish(String),
    Missing,
    Stub {
        path: String,
        words: u64,
    },
    Ambiguous,
}

fn in_metadata(path: &str) -> bool {
    path.split('/').any(|c| c == METADATA)
}

fn classify(row: Option<Row>, ignored: bool, notes: &[Match]) -> Class {
    let Some(row) = row else {
        return Class::Unrecorded;
    };
    if !row.skipped {
        return Class::OtherOutcome;
    }
    if ignored {
        return Class::Ignored;
    }
    if notes.iter().any(|n| n.full) {
        let open = notes.iter().find(|n| n.full && !in_metadata(&n.path));
        return match open {
            Some(n) if row.status == Some(BACKFILL_MARK) => Class::Finish(n.path.clone()),
            _ => Class::Present,
        };
    }
    let mut stubs = notes.iter().filter(|n| !in_metadata(&n.path));
    match (stubs.next(), stubs.next()) {
        (None, _) => Class::Missing,
        (Some(n), None) => Class::Stub {
            path: n.path.clone(),
            words: n.words,
        },
        (Some(_), Some(_)) => Class::Ambiguous,
    }
}

fn is_full(text: &str) -> bool {
    let doc = FrontmatterDoc::new(text);
    doc.get_bool("complete") == Some(true) || supersede::words(doc.body()) >= FULL_WORDS
}

/// `path`'s text: `None` when there is no file, `Some(None)` when it is not UTF-8.
fn read_note(ctx: &StepCtx<'_>, path: &str) -> Result<Option<Option<String>>, StepError> {
    let read = ctx
        .read(path)
        .map_err(|_| StepError::failed("backfill: a note could not be read"))?;
    Ok(read.map(|(b, _)| String::from_utf8(b).ok()))
}

fn load_match(ctx: &StepCtx<'_>, path: &str) -> Result<Option<Match>, StepError> {
    Ok(read_note(ctx, path)?.map(|text| {
        let (full, words) = text.map_or((true, 0), |t| {
            (is_full(&t), supersede::words(FrontmatterDoc::new(t).body()))
        });
        Match {
            path: path.to_owned(),
            full,
            words,
        }
    }))
}

/// Where a missing post's note goes.
enum Target {
    Free(String),
    /// A note whose frontmatter has this post's id.
    Own(String),
    /// Both names hold other notes.
    Taken,
}

/// `<slug>.md`, else `<slug> <hash>.md`, in `folder`.
fn target(ctx: &StepCtx<'_>, folder: &str, post: &BlogPost) -> Result<Target, StepError> {
    let slug = policy::note_name(post);
    for name in [
        format!("{slug}.md"),
        format!("{slug} {}.md", short_hash(&post.post_id)),
    ] {
        let path = join(folder, &name);
        match read_note(ctx, &path)? {
            None => return Ok(Target::Free(path)),
            Some(Some(t))
                if FrontmatterDoc::new(t.as_str())
                    .get_str("post-id")
                    .as_deref()
                    == Some(post.post_id.as_str()) =>
            {
                return Ok(Target::Own(path));
            }
            Some(_) => {}
        }
    }
    Ok(Target::Taken)
}

/// What is to be done with an item.
enum Work {
    Missing,
    Stub { path: String, words: u64 },
    Finish(String),
}

struct Item {
    post: BlogPost,
    status: Option<char>,
    work: Work,
    /// Set for missing and stubs by the text checks.
    evidence: Option<Evidence>,
}

#[derive(Default, Serialize)]
struct Counts {
    apply: bool,
    listed: usize,
    unrecorded: usize,
    other_outcome: usize,
    missing: usize,
    stub: usize,
    present: usize,
    interrupted: usize,
    copy_elsewhere: usize,
    collision: usize,
    not_listed: usize,
    left_out_ignored: usize,
    left_out_other_host: usize,
    left_out_paid: usize,
    left_out_founding: usize,
    left_out_probe_failed: usize,
    left_out_undated: usize,
    left_out_ambiguous: usize,
    failed: usize,
    #[serde(flatten)]
    applied: Option<Applied>,
}

#[derive(Default, Serialize)]
struct Applied {
    written: usize,
    filled: usize,
    recovered: usize,
    changed: usize,
    images_remote: u64,
    image_pass_errors: usize,
}

fn state_err(e: impl std::fmt::Display) -> StepError {
    StepError::failed(format!("state: {e}"))
}

/// The feed's posts, oldest first.
fn fetch_posts(row: &BlogSource) -> Result<Vec<BlogPost>, StepError> {
    let unreadable = || StepError::failed("backfill: the feed could not be read");
    let xml = match fetch_feeds(std::slice::from_ref(row))?.pop() {
        Some(Ok(x)) => x,
        Some(Err(e)) => {
            let d = StepError::from_fetch(&e);
            return Err(match d {
                StepError::Deferred { .. } => d,
                _ => unreadable(),
            });
        }
        None => return Err(unreadable()),
    };
    let items = cv_ingest::parse_feed(&xml).map_err(|_| unreadable())?;
    let mut posts = row.posts(&items);
    // Feeds list newest first; undated posts sort before dated ones.
    posts.reverse();
    posts.sort_by_key(publish_date);
    Ok(posts)
}

/// Classifies every listed post. Reads only.
fn select(
    ctx: &StepCtx<'_>,
    sidx: &SupersedeIndex,
    row: &BlogSource,
    posts: Vec<BlogPost>,
    c: &mut Counts,
) -> Result<Vec<Item>, StepError> {
    let (mut ids, mut url_ids) = (HashSet::new(), HashSet::new());
    let mut items = Vec::new();
    for post in posts {
        if !ids.insert(post.post_id.clone()) {
            continue;
        }
        c.listed += 1;
        if !url_ids.insert(post.url_id.clone()) {
            c.left_out_ambiguous += 1;
            continue;
        }
        let (state_row, ignored) = {
            let s = ctx.state();
            let found = s
                .tracker_item(KIND, row.key(), &post.post_id)
                .map_err(state_err)?;
            let status = s
                .tracker_item_status(KIND, row.key(), &post.post_id)
                .map_err(state_err)?;
            let ignored = s.is_ignored(KIND, &post.post_id).map_err(state_err)?
                || s.is_ignored(KIND, &post.url_id).map_err(state_err)?;
            let state_row = found.map(|r| Row {
                skipped: r.outcome == TrackerOutcome::Skipped,
                status: status.flatten(),
            });
            (state_row, ignored)
        };
        let mut notes = Vec::new();
        for p in sidx.identity_matches(std::slice::from_ref(&post.url), None) {
            notes.extend(load_match(ctx, &p)?);
        }
        let mut class = classify(state_row, ignored, &notes);
        if class == Class::Missing {
            let Some(date) = publish_date(&post) else {
                c.left_out_undated += 1;
                continue;
            };
            let (folder, _) = note_target(ctx, row, Some(date))?;
            match target(ctx, &folder, &post)? {
                Target::Free(_) => {}
                Target::Own(path) => {
                    notes.extend(load_match(ctx, &path)?);
                    class = classify(state_row, ignored, &notes);
                }
                Target::Taken => {
                    c.collision += 1;
                    continue;
                }
            }
        }
        let status = state_row.and_then(|r| r.status);
        let marked = status == Some(BACKFILL_MARK);
        let work = match class {
            Class::Unrecorded => {
                c.unrecorded += 1;
                continue;
            }
            Class::OtherOutcome => {
                c.other_outcome += 1;
                continue;
            }
            Class::Ignored => {
                c.left_out_ignored += 1;
                continue;
            }
            Class::Present => {
                c.present += 1;
                continue;
            }
            Class::Ambiguous => {
                c.left_out_ambiguous += 1;
                continue;
            }
            Class::Finish(path) => Work::Finish(path),
            Class::Missing => {
                c.missing += usize::from(!marked);
                Work::Missing
            }
            Class::Stub { path, words } => {
                c.stub += usize::from(!marked);
                Work::Stub { path, words }
            }
        };
        c.interrupted += usize::from(marked);
        items.push(Item {
            post,
            status,
            work,
            evidence: None,
        });
    }
    let recorded = ctx
        .state()
        .tracker_items_for_source(KIND, row.key(), usize::MAX)
        .map_err(state_err)?;
    c.not_listed = recorded
        .iter()
        .filter(|r| r.outcome == TrackerOutcome::Skipped && !ids.contains(&r.item_id))
        .count();
    Ok(items)
}

/// Gets the text of the missing posts and stubs and drops the items that may not or cannot be
/// written.
fn with_text(
    ctx: &StepCtx<'_>,
    sidx: &SupersedeIndex,
    row: &BlogSource,
    mut items: Vec<Item>,
    c: &mut Counts,
) -> Result<Vec<Item>, StepError> {
    let needs_text = |i: &Item| !matches!(i.work, Work::Finish(_));
    items.retain(|i| {
        let keep = !needs_text(i) || same_site(&i.post.url, row.key());
        c.left_out_other_host += usize::from(!keep);
        keep
    });
    let probes = probe_posts(items.iter().filter(|i| needs_text(i)).map(|i| &i.post))?;
    items.retain(|i| {
        if !needs_text(i) {
            return true;
        }
        let refused = match probes.get(&i.post.post_id) {
            None | Some(Some((Access::Free, _))) => return true,
            Some(Some((Access::Paid, _))) => &mut c.left_out_paid,
            Some(Some((Access::Founding, _))) => &mut c.left_out_founding,
            Some(None | Some((Access::Unknown, _))) => &mut c.left_out_probe_failed,
        };
        *refused += 1;
        false
    });
    if row.body == BodyMode::Page {
        fill_pages(
            items
                .iter_mut()
                .filter(|i| needs_text(i) && !i.post.has_body())
                .map(|i| &mut i.post)
                .collect(),
        )?;
    }
    let cfg = ctx.config.pipelines();
    let mut out = Vec::new();
    for mut item in items {
        if !needs_text(&item) {
            out.push(item);
            continue;
        }
        let ev = evidence_for(
            &item.post,
            probes.get(&item.post.post_id),
            row,
            cfg.blogs.complete_percent,
        );
        let body = body_markdown(&item.post);
        let longer = match item.work {
            Work::Stub { words, .. } => supersede::words(&body) > words,
            _ => true,
        };
        if !item.post.has_body() || ev.complete != Some(true) || !longer {
            c.failed += 1;
            continue;
        }
        if matches!(item.work, Work::Missing) {
            let mut inc = incoming(row, row.key(), &item.post, &body, ev.access, ev.complete);
            // No address, so that an old metadata note cannot answer by identity.
            inc.urls.clear();
            inc.host = canonical_bare_host(&item.post.url);
            let found = supersede::preview(ctx, sidx, &cfg.supersede, &inc)
                .map_err(|_| StepError::failed("backfill: a note could not be compared"))?;
            if found.path.is_some_and(|p| !in_metadata(&p)) {
                c.copy_elsewhere += 1;
                continue;
            }
        }
        item.evidence = Some(ev);
        out.push(item);
    }
    Ok(out)
}

/// How one applied item ended.
enum Done {
    Written,
    Filled,
    Recovered,
    Changed,
    Collision,
}

/// Applies one item in the order the module doc gives.
fn apply_item(
    ctx: &mut StepCtx<'_>,
    sidx: &SupersedeIndex,
    row: &BlogSource,
    item: &Item,
    applied: &mut Applied,
    paths: &mut Vec<String>,
) -> Result<Done, StepError> {
    let post = &item.post;
    let key = (KIND, row.key(), post.post_id.as_str());
    if !ctx
        .state()
        .mark_backfill(key, item.status)
        .map_err(state_err)?
    {
        return Ok(Done::Changed);
    }
    hook_point!(Mark);
    let path = match (&item.work, &item.evidence) {
        (Work::Finish(path), _) => path.clone(),
        (Work::Missing, Some(ev)) => {
            let date = publish_date(post);
            let (folder, tags) = note_target(ctx, row, date)?;
            let path = match target(ctx, &folder, post)? {
                Target::Free(p) => p,
                Target::Own(_) => return Ok(Done::Changed),
                Target::Taken => return Ok(Done::Collision),
            };
            if !create_note(ctx, row, post, ev, &tags, &path)? {
                return Ok(Done::Changed);
            }
            paths.push(path.clone());
            path
        }
        (Work::Stub { path, .. }, Some(ev)) => {
            let body = body_markdown(post);
            let inc = incoming(row, row.key(), post, &body, ev.access, ev.complete);
            let keys: MatchKeys = [&post.url, &post.post_id]
                .into_iter()
                .flat_map(|v| value_keys(v, sidx.pubs(), None))
                .collect();
            let chosen = supersede::replace_chosen(ctx, path, &inc, |text| {
                let doc = FrontmatterDoc::new(text);
                !is_full(text)
                    && ["source", "post-id"].into_iter().any(|k| {
                        doc.get_str(k)
                            .is_some_and(|v| intersects(&value_keys(&v, sidx.pubs(), None), &keys))
                    })
            })?;
            match chosen {
                Chosen::Replaced => {}
                Chosen::Declined => return Ok(Done::Changed),
                Chosen::NotSaved => {
                    return Err(StepError::failed("the old text could not be saved"));
                }
            }
            paths.push(path.clone());
            path.clone()
        }
        (_, None) => return Err(StepError::failed("the item has no text")),
    };
    hook_point!(Note);
    match localize_note(ctx, &path) {
        Ok(o) => {
            for k in ["failed", "throttled", "ineligible"] {
                applied.images_remote += o.vars.get(k).and_then(Value::as_u64).unwrap_or(0);
            }
        }
        Err(e) => {
            applied.image_pass_errors += 1;
            tracing::warn!(path = %path, error = %e, "backfill: inline localize failed");
        }
    }
    lint_note(ctx, &path)?;
    admit_or_log(ctx, &path);
    hook_point!(Admit);
    let day = publish_date(post).map(|d| d.format("%Y-%m-%d").to_string());
    let words = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let (done, access, complete, word_count, full_words) = match &item.evidence {
        Some(ev) => (
            if matches!(item.work, Work::Missing) {
                Done::Written
            } else {
                Done::Filled
            },
            ev.access.map(|a| a.as_str().to_owned()),
            ev.complete,
            super::blogs::body_words(post),
            ev.full_words.map(i64::from),
        ),
        None => {
            let text = read_note(ctx, &path)?
                .flatten()
                .ok_or_else(|| StepError::failed("the note is gone"))?;
            let doc = FrontmatterDoc::new(text);
            (
                Done::Recovered,
                doc.get_str("access"),
                doc.get_bool("complete"),
                Some(words(supersede::words(doc.body()))),
                None,
            )
        }
    };
    let promotion = TrackerPromotion {
        note_path: &path,
        day: day.as_deref(),
        word_count,
        access: access.as_deref(),
        complete,
        full_word_count: full_words,
        full_body: Some(true),
    };
    let promoted = ctx
        .state()
        .promote_backfilled(key, promotion)
        .map_err(state_err)?;
    Ok(if promoted { done } else { Done::Changed })
}

/// Runs the backfill.
pub(super) fn run(ctx: &mut StepCtx<'_>, job: &Job) -> Result<StepOutcome, StepError> {
    let row = source_row(ctx.config, &job.source).map_err(StepError::failed)?;
    let sidx = SupersedeIndex::build(ctx)?;
    let posts = fetch_posts(&row)?;
    let mut c = Counts {
        apply: job.apply,
        ..Counts::default()
    };
    let items = select(ctx, &sidx, &row, posts, &mut c)?;
    let items = with_text(ctx, &sidx, &row, items, &mut c)?;
    let mut out = StepOutcome::default();
    if job.apply {
        let mut applied = Applied::default();
        for item in &items {
            match apply_item(ctx, &sidx, &row, item, &mut applied, &mut out.output_paths) {
                Ok(Done::Written) => applied.written += 1,
                Ok(Done::Filled) => applied.filled += 1,
                Ok(Done::Recovered) => applied.recovered += 1,
                Ok(Done::Changed) => applied.changed += 1,
                Ok(Done::Collision) => c.collision += 1,
                Err(e) => {
                    c.failed += 1;
                    tracing::warn!(source = %row.name, error = %e, "backfill: item failed");
                }
            }
        }
        c.applied = Some(applied);
    }
    out.set_vars(&c);
    Ok(out)
}

#[cfg(test)]
#[path = "backfill_tests.rs"]
mod tests;
