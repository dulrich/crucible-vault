//! `tracker_seed` (plan `multi-host-hub` WP-4): records what the YouTube and blog trackers would
//! surface from before a cutoff as already seen, run by `cv tracker seed --before <time>
//! [--apply]` through the `tracker-seed` action.
//!
//! It looks at exactly what the trackers fetch, through their own source selection, fetch and
//! seen check ([`youtube`], [`blogs`], [`SeenSet`]), and gives each item one class:
//!
//! - **seen**: the tracker would skip it already;
//! - **old**: published before the cutoff. `apply` records it as a closed `Skipped` row (status
//!   `-`, so the reconcile's open-row pass never picks it up), with a blog post's `full_body`
//!   evidence, so a `body = "auto"` feed keeps its automatable window;
//! - **new**: published at or after the cutoff, never recorded;
//! - **undated**: no usable publish time ([`classify`]), never recorded: the next tracker run
//!   surfaces it, because showing an old item once beats losing one.
//!
//! Without `apply` nothing is written but the report file. A kind's first-run seed is persisted
//! before its first cutoff row, which would otherwise end the first run and disable that seed.
//!
//! Failure is data: a failed source is listed in the outcome and nothing is recorded for it; the
//! step fails only on bad job params, a `state.db` error or an unwritable report, and never
//! defers. Job params: `before` (RFC 3339 with an offset), `apply` (bool, absent = false). The
//! step takes no TOML params. Outcome vars: [`TrackerSeedOutcome`]; item titles go only to the
//! report.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Utc};
use cv_actions::{ConfigSet, StepKind};
use cv_ingest::youtube::watch_url;
use cv_protocol::{TrackerOutcome, TrackerSeedFailure, TrackerSeedKind, TrackerSeedOutcome};
use cv_state::TrackerItem;
use serde_json::{Map, Value};

use super::super::web::{local_day, secret};
use super::super::youtube::{API_KEY_SECRET, no_key};
use super::super::{StepCtx, StepError, StepModule, StepOutcome};
use super::{SeenSet, blogs, youtube};
use crate::now_ms;

/// The directory of the report files, beside `state.db`.
const REPORT_DIR: &str = "tracker-seed";

/// The `tracker_seed` step (no TOML params; unknown keys disarm, I5).
pub(crate) struct TrackerSeed;

impl StepModule for TrackerSeed {
    type Params = ();

    fn hub_only(_: StepKind) -> bool {
        true
    }

    fn service_key(kind: StepKind, _: &toml::Table, _: &ConfigSet) -> crate::steps::ServiceKey {
        crate::steps::no_static_service(kind)
    }

    fn parse(kind: StepKind, t: &toml::Table, _config: &ConfigSet) -> Result<(), String> {
        super::super::no_params(kind, t)
    }

    fn run((): (), ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        run(ctx)
    }
}

/// Parses a cutoff: a full RFC 3339 time with an offset, taken as given (no trimming, no
/// date-only form). The error names the value.
pub(crate) fn parse_cutoff(v: &str) -> Result<DateTime<FixedOffset>, String> {
    DateTime::parse_from_rfc3339(v).map_err(|_| {
        format!("{v:?} is not an RFC 3339 time with an offset (like 2026-12-19T20:40:23-06:00)")
    })
}

/// The job params: the cutoff as given and parsed, and whether to apply.
fn job_params(p: &Map<String, Value>) -> Result<(String, DateTime<FixedOffset>, bool), String> {
    let before = match p.get("before") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => return Err(format!("job param `before` {v} is not a string")),
        None => return Err("job param `before` is required".into()),
    };
    let cutoff = parse_cutoff(&before).map_err(|e| format!("job param `before`: {e}"))?;
    let apply = match p.get("apply") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(v) => return Err(format!("job param `apply` {v} is not a boolean")),
    };
    Ok((before, cutoff, apply))
}

/// A publish time as a feed states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Published {
    /// A time with a known offset.
    At(DateTime<FixedOffset>),
    /// A date, or a time whose offset is unknown.
    Day(NaiveDate),
}

/// The zone names an RFC 2822 time may carry with a defined offset. `chrono` reads any other
/// name as UTC, which could move an item across the cutoff.
const RFC2822_ZONES: [&str; 12] = [
    "GMT", "UT", "UTC", "Z", "EST", "EDT", "CST", "CDT", "MST", "MDT", "PST", "PDT",
];

/// Parses a raw feed time: ISO 8601 / RFC 3339 or RFC 2822 (its weekday is ignored: feeds get it
/// wrong). `None`: empty or not a time.
fn parse_published(raw: &str) -> Option<Published> {
    let t = raw.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(t) {
        return Some(Published::At(d));
    }
    // ISO offsets RFC 3339 rejects (`+0000`), and RFC 2822 without its weekday.
    if let Ok(d) = DateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(Published::At(d));
    }
    let rest = t.split_once(',').map_or(t, |(_, r)| r).trim();
    let (stamp, zone) = rest.rsplit_once(char::is_whitespace).unwrap_or((rest, ""));
    let named = !zone.is_empty() && zone.bytes().all(|b| b.is_ascii_alphabetic());
    let known = !named || RFC2822_ZONES.iter().any(|z| z.eq_ignore_ascii_case(zone));
    if known && let Ok(d) = DateTime::parse_from_rfc2822(rest) {
        return Some(Published::At(d));
    }
    let bare = if known { rest } else { stamp.trim_end() };
    let time = [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%d %b %Y %H:%M:%S",
    ]
    .iter()
    .find_map(|f| NaiveDateTime::parse_from_str(bare, f).ok())
    .map(|d| d.date());
    time.or_else(|| {
        ["%Y-%m-%d", "%d %b %Y"]
            .iter()
            .find_map(|f| NaiveDate::parse_from_str(bare, f).ok())
    })
    .map(Published::Day)
}

/// The class of an unseen item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Published before the cutoff, at this time (a date counts from its midnight).
    Old(DateTime<Utc>),
    New,
    Undated,
}

/// Classifies an unseen item by its raw publish time. A time compares with the cutoff itself; a
/// date (or a time without an offset) with the cutoff's date in the cutoff's own offset, and the
/// cutoff's own day decides nothing.
fn classify(published: &str, cutoff: &DateTime<FixedOffset>) -> Class {
    match parse_published(published) {
        None => Class::Undated,
        Some(Published::At(t)) if t < *cutoff => Class::Old(t.to_utc()),
        Some(Published::At(_)) => Class::New,
        Some(Published::Day(d)) => match d.cmp(&cutoff.date_naive()) {
            std::cmp::Ordering::Less => {
                // Midnight in the cutoff's offset.
                let east = i64::from(cutoff.offset().local_minus_utc());
                Class::Old(d.and_time(NaiveTime::MIN).and_utc() - TimeDelta::seconds(east))
            }
            std::cmp::Ordering::Equal => Class::Undated,
            std::cmp::Ordering::Greater => Class::New,
        },
    }
}

/// One unseen item of a source.
struct Item {
    id: String,
    title: String,
    url: String,
    /// The raw publish time (empty: none).
    published: String,
    full_body: Option<bool>,
    word_count: Option<i64>,
}

/// One run: its settings and what it gathers over both kinds.
struct Run {
    cutoff: DateTime<FixedOffset>,
    apply: bool,
    failed: Vec<TrackerSeedFailure>,
    /// Report lines.
    undated: Vec<String>,
    new: Vec<String>,
}

impl Run {
    fn fail(&mut self, counts: &mut TrackerSeedKind, name: &str, reason: String) {
        tracing::warn!(kind = %counts.kind, source = %name, reason = %reason, "tracker_seed: source failed");
        counts.failed += 1;
        self.failed.push(TrackerSeedFailure {
            kind: counts.kind.clone(),
            name: name.to_owned(),
            reason,
        });
    }

    /// Classifies the unseen `items` (oldest first) of source `key` and, on `apply`, records the
    /// old ones in one transaction: `first_seen_ms` rises from the oldest to the newest, because
    /// the automatable window reads a source's rows by it.
    fn source(
        &mut self,
        ctx: &StepCtx<'_>,
        counts: &mut TrackerSeedKind,
        key: &str,
        name: &str,
        items: Vec<Item>,
    ) -> Result<(), StepError> {
        let mut old = Vec::new();
        for it in items {
            let (class, lines) = match classify(&it.published, &self.cutoff) {
                Class::Old(at) => {
                    counts.old += 1;
                    old.push((at, it));
                    continue;
                }
                Class::New => {
                    counts.new += 1;
                    ("new", &mut self.new)
                }
                Class::Undated => {
                    counts.undated += 1;
                    ("undated", &mut self.undated)
                }
            };
            let fields = [
                &counts.kind,
                class,
                name,
                &it.id,
                &it.published,
                &it.title,
                &it.url,
            ];
            lines.push(fields.map(field).join("\t"));
        }
        if !self.apply || old.is_empty() {
            return Ok(());
        }
        old.sort_by_key(|(at, _)| *at);
        let first = now_ms() - i64::try_from(old.len()).unwrap_or(0);
        let day = local_day();
        let rows: Vec<TrackerItem> = (first..)
            .zip(old)
            .map(|(first_seen_ms, (_, it))| TrackerItem {
                source_kind: counts.kind.clone(),
                source_key: key.to_owned(),
                item_id: it.id,
                title: it.title,
                url: it.url,
                first_seen_ms,
                day: day.clone(),
                outcome: TrackerOutcome::Skipped,
                score: None,
                full_body: it.full_body,
                note_path: None,
                source_name: Some(name.to_owned()).filter(|n| !n.is_empty()),
                duration_s: None,
                word_count: it.word_count,
                access: None,
                complete: None,
                full_word_count: None,
            })
            .collect();
        ctx.state().insert_tracker_items(&rows, Some('-'))?;
        Ok(())
    }

    /// The seen-set of `kind`; only `apply` persists its first-run seed.
    fn seen(
        &self,
        ctx: &StepCtx<'_>,
        kind: &str,
        prop: &str,
        seed: impl FnOnce(&StepCtx<'_>) -> BTreeSet<String>,
    ) -> Result<SeenSet, StepError> {
        if self.apply {
            SeenSet::load(ctx, kind, prop, seed)
        } else {
            SeenSet::preview(ctx, kind, prop, seed)
        }
    }

    fn youtube(&mut self, ctx: &StepCtx<'_>) -> Result<TrackerSeedKind, StepError> {
        let mut counts = counts_of(youtube::KIND);
        if !ctx.config.pipelines().youtube.enabled {
            counts.disabled = true;
            return Ok(counts);
        }
        let sources = youtube::tracked_sources(ctx);
        counts.sources = sources.rows.len();
        counts.excluded = sources.excluded;
        counts.invalid = sources.invalid;
        // Before the key check and every fetch: the first-run seed never depends on them.
        let mut seen = self.seen(ctx, youtube::KIND, youtube::PROP, youtube::seed)?;
        let Some(api_key) = secret(API_KEY_SECRET) else {
            for c in &sources.rows {
                self.fail(&mut counts, &c.record.name, no_key().to_string());
            }
            return Ok(counts);
        };
        let lists = youtube::fetch_uploads(&api_key, &sources.rows, uploads_window(ctx.config)?)?;
        for (c, list) in sources.rows.iter().zip(lists) {
            youtube::record_listing(ctx, &list);
            let list = match list {
                Ok(v) => v,
                Err(e) => {
                    self.fail(&mut counts, &c.record.name, e.to_string());
                    continue;
                }
            };
            let listed: BTreeSet<String> = list
                .iter()
                .map(|i| i.content_details.video_id.trim().to_owned())
                .filter(|id| !id.is_empty())
                .collect();
            let fresh = youtube::fresh_uploads(list, &seen);
            counts.seen += listed.len() - fresh.len();
            let items = fresh
                .into_iter()
                .map(|(id, up)| {
                    seen.insert(&id);
                    Item {
                        url: watch_url(&id),
                        id,
                        title: up.snippet.title,
                        published: up.content_details.video_published_at.unwrap_or_default(),
                        full_body: None,
                        word_count: None,
                    }
                })
                .collect();
            self.source(ctx, &mut counts, &c.id, &c.record.name, items)?;
        }
        Ok(counts)
    }

    fn blogs(&mut self, ctx: &StepCtx<'_>) -> Result<TrackerSeedKind, StepError> {
        let mut counts = counts_of(blogs::KIND);
        if !ctx.config.pipelines().blogs.enabled {
            counts.disabled = true;
            return Ok(counts);
        }
        let sources = blogs::tracked_sources(ctx);
        counts.sources = sources.rows.len();
        counts.excluded = sources.excluded;
        counts.invalid = sources.invalid;
        let mut seen = self.seen(ctx, blogs::KIND, blogs::PROP, |_| BTreeSet::new())?;
        let sidx = blogs::identity_index(ctx);
        let feeds = blogs::fetch_feeds(&sources.rows)?;
        for (row, feed) in sources.rows.iter().zip(feeds) {
            let parsed = feed.map_err(|e| e.to_string()).and_then(|xml| {
                // The parser's message can quote the feed.
                cv_ingest::parse_feed(&xml).map_err(|_| "the feed could not be parsed".to_owned())
            });
            let entries = match parsed {
                Ok(v) => v,
                Err(reason) => {
                    self.fail(&mut counts, &row.name, reason);
                    continue;
                }
            };
            let mut items = Vec::new();
            for entry in entries.iter().rev() {
                // One entry at a time: the raw publish time stays with the post it produced.
                for post in row.posts(std::slice::from_ref(entry)) {
                    if blogs::is_seen(&seen, &sidx, &post) {
                        counts.seen += 1;
                        continue;
                    }
                    seen.insert(&post.post_id);
                    items.push(Item {
                        full_body: Some(post.has_body()),
                        word_count: blogs::body_words(&post),
                        id: post.post_id,
                        title: post.title,
                        url: post.url,
                        published: entry.published.clone(),
                    });
                }
            }
            self.source(ctx, &mut counts, row.key(), &row.name, items)?;
        }
        Ok(counts)
    }
}

fn counts_of(kind: &str) -> TrackerSeedKind {
    TrackerSeedKind {
        kind: kind.to_owned(),
        ..TrackerSeedKind::default()
    }
}

/// The uploads window of the config's `track_youtube` step (the widest, should several actions
/// have one), else the tracker's default.
fn uploads_window(config: &ConfigSet) -> Result<u32, StepError> {
    let mut widest = None;
    for step in config.armed_actions().flat_map(|a| &a.steps) {
        if step.kind() == StepKind::TrackYoutube {
            widest = widest.max(Some(
                youtube::limit(&step.params).map_err(StepError::failed)?,
            ));
        }
    }
    widest.map_or_else(
        || youtube::limit(&toml::Table::new()).map_err(StepError::failed),
        Ok,
    )
}

/// `s` as one TSV field.
fn field(s: &str) -> String {
    s.trim().replace(['\t', '\n', '\r'], " ")
}

/// Writes the report through a temp file and a rename, under a name no earlier run used.
fn write_report(dir: &Path, apply: bool, lines: &[&[String]]) -> std::io::Result<PathBuf> {
    let mut text = String::from("kind\tclass\tsource\titem_id\tpublished\ttitle\turl\n");
    for l in lines.iter().copied().flatten() {
        let _ = writeln!(text, "{l}");
    }
    std::fs::create_dir_all(dir)?;
    let mode = if apply { "apply" } else { "preview" };
    let path = loop {
        let stamp = Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
        let p = dir.join(format!("{stamp}-{mode}.tsv"));
        if !p.try_exists()? {
            break p;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    let tmp = path.with_extension("tsv.tmp");
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
    Ok(path)
}

/// Executes the step.
fn run(ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
    let (before, cutoff, apply) =
        job_params(ctx.params).map_err(|e| StepError::failed(format!("tracker_seed: {e}")))?;
    let state_db = ctx.state().path();
    let dir = state_db
        .as_deref()
        .and_then(Path::parent)
        .ok_or_else(|| StepError::failed("tracker_seed: state.db has no directory"))?
        .join(REPORT_DIR);
    let mut run = Run {
        cutoff,
        apply,
        failed: Vec::new(),
        undated: Vec::new(),
        new: Vec::new(),
    };
    let kinds = vec![run.youtube(ctx)?, run.blogs(ctx)?];
    let report = write_report(&dir, apply, &[&run.undated, &run.new]).map_err(|e| {
        StepError::failed(format!("tracker_seed: report in {}: {e}", dir.display()))
    })?;
    let mut out = StepOutcome::default();
    out.set_vars(&TrackerSeedOutcome {
        apply,
        before,
        kinds,
        failed_sources: run.failed,
        report: report.display().to_string(),
    });
    Ok(out)
}

#[cfg(test)]
#[path = "seed_tests.rs"]
mod tests;
