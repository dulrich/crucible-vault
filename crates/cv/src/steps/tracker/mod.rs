//! Trackers (plan `v0-automation-pipelines` WP-7/WP-8): the source-kind-generic tracker core plus
//! one submodule per source family.
//!
//! Core pieces (WP-8's blog tracker builds on them):
//!
//! - [`SeenSet`]: `tracker_items` ids + `ignored_ids` + an index prop (`yt-video-id`, `post-id`,
//!   …), seeded once on the kind's first run (rows persisted as `Skipped`; YouTube seeds from its
//!   `_yt_metadata` notes, blogs seed nothing) so trackers start from config and state.db only;
//! - [`fetch_bounded`](super::util::fetch_bounded): the per-run fetch loop, at most
//!   [`MAX_IN_FLIGHT`](super::util::MAX_IN_FLIGHT) requests in flight;
//! - [`emit_line`]: one daily intake line through the `tracker-intake` capture preset, with
//!   item-level replay (audit E2): recorded → skip; URL already in the daily note → record only
//!   (crash between write and record); else write, then record.
//!
//! Crucible reference: `src/orchestration/workflows/FeedTrackerWorkflow.ts` and
//! `utils/feedIntake.ts` (seen-set + intake notes). Dropped as Obsidian-induced: the per-run
//! intake notes (lines go to the daily note instead, plan
//! Decisions locked "Tracker intake → daily lines") and the metadata-cache vault scan (the index
//! prop query replaces it).

pub(crate) mod backfill;
pub mod blogs;
pub(crate) mod seed;
pub mod substack;
pub mod youtube;

use std::collections::{BTreeSet, HashSet};

use cv_actions::ConfigSet;
use cv_actions::pipelines::IntakeMode;
use cv_protocol::TrackerOutcome;
use cv_state::TrackerItem;
use serde_json::{Value, json};

use super::web::{block_on, local_day};
use super::{StepCtx, StepError, capture, materialize};
use crate::now_ms;

/// The `[[capture]]` preset intake lines go through (`captures.toml`).
pub const INTAKE_PRESET: &str = "tracker-intake";
/// The intake line format when the preset is not configured.
pub const INTAKE_FORMAT: &str = "- [ ] [{{vars.title}}]({{vars.url}}) — {{vars.source}}";
/// The daily-note section intake lines go into when the preset is not configured.
pub const INTAKE_SECTION: &str = "# Intake";

/// One tracked item about to be recorded / surfaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// `youtube` | `blog`.
    pub source_kind: String,
    /// Channel id / feed URL.
    pub source_key: String,
    /// Display name of the source (`{{vars.source}}`).
    pub source_name: String,
    /// Video id / post id.
    pub item_id: String,
    /// Item title (raw; escaped for the line).
    pub title: String,
    /// Item URL.
    pub url: String,
    /// Duration in seconds (YouTube), when known.
    pub duration_s: Option<i64>,
    /// Body word count (blogs with a full body), when known.
    pub word_count: Option<i64>,
    /// Probed access tier (`free`/`paid`/`founding`/`unknown`; blogs, plan auto-intake-sprint).
    pub access: Option<String>,
    /// Whether the delivered body is the complete post (`None` = unknown).
    pub complete: Option<bool>,
    /// The probe's full post word count.
    pub full_word_count: Option<i64>,
}

/// Records `c` with `outcome` (first sighting wins). Returns whether it was newly inserted.
pub fn record(
    ctx: &StepCtx<'_>,
    c: &Candidate,
    outcome: TrackerOutcome,
) -> Result<bool, StepError> {
    record_with(ctx, c, outcome, None, None, None, None)
}

/// [`record`] with the blog automatable evidence (`full_body`, WP-8), the importance `score`
/// (WP-10) and a captured note's vault-relative path (`Note` outcomes, round-5 WP-11).
///
/// Every recording ends with the capture follow-up
/// ([`super::tier_close::close_or_admit`]): the row closes when it is above its publication's
/// tier, otherwise `admit` (a note in its final form) has its stages admitted. A row of no known
/// publication never closes, so the follow-up is a no-op for it unless `admit` names a note.
pub(crate) fn record_with(
    ctx: &StepCtx<'_>,
    c: &Candidate,
    outcome: TrackerOutcome,
    full_body: Option<bool>,
    score: Option<f64>,
    note_path: Option<String>,
    admit: Option<&str>,
) -> Result<bool, StepError> {
    let inserted = ctx
        .state()
        .insert_tracker_item(&TrackerItem {
            source_kind: c.source_kind.clone(),
            source_key: c.source_key.clone(),
            item_id: c.item_id.clone(),
            title: c.title.clone(),
            url: c.url.clone(),
            first_seen_ms: now_ms(),
            day: local_day(),
            outcome,
            score,
            full_body,
            note_path,
            source_name: Some(c.source_name.clone()).filter(|n| !n.is_empty()),
            duration_s: c.duration_s,
            word_count: c.word_count,
            access: c.access.clone(),
            complete: c.complete,
            full_word_count: c.full_word_count,
        })
        .map_err(StepError::from)?;
    super::tier_close::close_or_admit(ctx, &c.source_kind, &c.source_key, &c.item_id, admit);
    Ok(inserted)
}

/// Name self-heal (plan `intake-view-source-length` WP-1): fills `source_name` on every row of
/// each configured `(source_key, source_name)` of `kind` where it is still NULL (rows recorded
/// before state.db v7). Runs for every configured source on every tracker run — independent of
/// fetch results and fresh items — and never counts as a new item. The store raises the
/// `tracker_items` change signal only when rows changed.
pub(crate) fn heal_source_names<'k>(
    ctx: &StepCtx<'_>,
    kind: &str,
    sources: impl IntoIterator<Item = (&'k str, &'k str)>,
) -> Result<usize, StepError> {
    let mut db = ctx.state();
    let mut n = 0;
    for (key, name) in sources {
        if key.is_empty() || name.is_empty() {
            continue;
        }
        n += db.fill_tracker_source_name(kind, key, name)?;
    }
    Ok(n)
}

/// The tracker seen-set of one source kind.
pub struct SeenSet {
    ids: HashSet<String>,
    prop: String,
    index: Option<cv_index::Reader>,
}

impl SeenSet {
    /// Loads the seen-set of `kind`: every `tracker_items` id + every `ignored_ids` id of `kind`,
    /// plus index notes whose `prop` equals an id (checked per candidate). On the kind's first run
    /// (no `tracker_items` rows) `seed` supplies the ids the vault already surfaced;
    /// they are persisted as `Skipped` rows (`source_key = "seed"`), so the seeding happens once.
    pub fn load(
        ctx: &StepCtx<'_>,
        kind: &str,
        prop: &str,
        seed: impl FnOnce(&StepCtx<'_>) -> BTreeSet<String>,
    ) -> Result<Self, StepError> {
        if let Some(seeds) = first_run_seeds(ctx, kind, seed)? {
            tracing::info!(
                kind,
                seeded = seeds.len(),
                "tracker first run: seen-set seeded"
            );
            let (first_seen_ms, day) = (now_ms(), local_day());
            let rows: Vec<TrackerItem> = seeds
                .into_iter()
                .map(|item_id| TrackerItem {
                    source_kind: kind.to_owned(),
                    source_key: "seed".into(),
                    item_id,
                    title: String::new(),
                    url: String::new(),
                    first_seen_ms,
                    day: day.clone(),
                    outcome: TrackerOutcome::Skipped,
                    score: None,
                    full_body: None,
                    note_path: None,
                    source_name: None,
                    duration_s: None,
                    word_count: None,
                    access: None,
                    complete: None,
                    full_word_count: None,
                })
                .collect();
            // All or nothing: one row of a half-written seed would end the first run for good.
            ctx.state().insert_tracker_items(&rows, None)?;
        }
        Self::from_state(ctx, kind, prop)
    }

    /// [`Self::load`] without a write: the first run's seed ids are held in memory only.
    pub(crate) fn preview(
        ctx: &StepCtx<'_>,
        kind: &str,
        prop: &str,
        seed: impl FnOnce(&StepCtx<'_>) -> BTreeSet<String>,
    ) -> Result<Self, StepError> {
        let seeds = first_run_seeds(ctx, kind, seed)?;
        let mut seen = Self::from_state(ctx, kind, prop)?;
        seen.ids.extend(seeds.into_iter().flatten());
        Ok(seen)
    }

    /// The seen-set as `state.db` and the index hold it now.
    fn from_state(ctx: &StepCtx<'_>, kind: &str, prop: &str) -> Result<Self, StepError> {
        let (mut ids, ignored) = {
            let s = ctx.state();
            (s.tracker_item_ids(kind)?, s.ignored_ids(kind)?)
        };
        ids.extend(ignored);
        let index = match ctx.index() {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(error = %e, "tracker: index unavailable; seen-set without props");
                None
            }
        };
        Ok(Self {
            ids: ids.into_iter().collect(),
            prop: prop.to_owned(),
            index,
        })
    }

    /// Whether `id` was already seen (state, ignored, or a vault note carrying the prop).
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        if self.ids.contains(id) {
            return true;
        }
        self.index.as_ref().is_some_and(|r| {
            r.query()
                .files_with_prop(&self.prop, &json!(id))
                .is_ok_and(|rows| !rows.is_empty())
        })
    }

    /// Marks `id` seen for the rest of the run.
    pub fn insert(&mut self, id: &str) {
        self.ids.insert(id.to_owned());
    }
}

/// The ids `seed` supplies when this is `kind`'s first run (no `tracker_items` rows), else `None`.
fn first_run_seeds(
    ctx: &StepCtx<'_>,
    kind: &str,
    seed: impl FnOnce(&StepCtx<'_>) -> BTreeSet<String>,
) -> Result<Option<BTreeSet<String>>, StepError> {
    let first = !ctx.state().has_tracker_items(kind)?;
    Ok(first.then(|| seed(ctx)))
}

/// The `capture` params that write intake lines: the `tracker-intake` preset when
/// `captures.toml` defines it, else the same settings inline.
fn intake_capture(config: &ConfigSet, cancelled: bool) -> Result<capture::Params, StepError> {
    let has_preset = match config.table("captures.toml").get("capture") {
        Some(toml::Value::Array(a)) => a
            .iter()
            .filter_map(toml::Value::as_table)
            .any(|e| e.get("name").and_then(toml::Value::as_str) == Some(INTAKE_PRESET)),
        _ => false,
    };
    let mut p = if has_preset {
        capture::Params::preset(config, INTAKE_PRESET).map_err(StepError::failed)?
    } else {
        capture::Params {
            target: capture::Target::Period("day"),
            mode: capture::Mode::Append,
            path: None,
            section: Some(INTAKE_SECTION.into()),
            section_from_source: false,
            format: Some(INTAKE_FORMAT.into()),
            source_line: false,
            value: None,
        }
    };
    if cancelled {
        // Round-8 WP-1: an ignored short's line is a cancelled task (`- [-] …`).
        let format = p.format.as_deref().unwrap_or(INTAKE_FORMAT);
        p.format = Some(cancelled_format(format));
    }
    Ok(p)
}

/// `format` with its first open task box (`[ ]`) turned cancelled (`[-]`).
fn cancelled_format(format: &str) -> String {
    format.replacen("[ ]", "[-]", 1)
}

/// Today's daily note path (`captures.toml` `[periods.day]`).
fn daily_path(ctx: &StepCtx<'_>) -> Result<String, StepError> {
    let per = materialize::period(ctx.config, "day", None).map_err(StepError::failed)?;
    per.note_path(materialize::now().date())
}

/// What [`emit_line`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emitted {
    /// Already recorded: nothing written.
    AlreadyRecorded,
    /// The URL was already in the daily note (an interrupted run): recorded, nothing written.
    Recovered,
    /// The line was written and recorded.
    Written,
    /// `[intake] mode = "view"`: recorded only, nothing written.
    Recorded,
}

/// Writes one intake line for `c` into today's daily note via the `tracker-intake` capture and
/// records it as `Line`, in the replay-safe order (audit E2 pin): (a) recorded → skip; (b) the
/// daily note already contains `c.url` → record, skip; (c) write, then record. Written paths are
/// appended to `out_paths`.
pub fn emit_line(
    ctx: &mut StepCtx<'_>,
    c: &Candidate,
    out_paths: &mut Vec<String>,
) -> Result<Emitted, StepError> {
    emit_line_with(ctx, c, None, out_paths)
}

/// [`emit_line`] for an ignored item (round-8 WP-1): recorded as `Ignored` with task status `-`
/// (cancelled); in `[intake] mode = "lines"` its line is written as `- [-] …`. Never scored.
pub fn emit_cancelled(
    ctx: &mut StepCtx<'_>,
    c: &Candidate,
    out_paths: &mut Vec<String>,
) -> Result<Emitted, StepError> {
    emit_inner(ctx, c, None, true, out_paths)
}

/// [`emit_line`] recording the blog automatable evidence `full_body` on the row (WP-8).
pub(crate) fn emit_line_with(
    ctx: &mut StepCtx<'_>,
    c: &Candidate,
    full_body: Option<bool>,
    out_paths: &mut Vec<String>,
) -> Result<Emitted, StepError> {
    emit_inner(ctx, c, full_body, false, out_paths)
}

/// Records `c` as `Ignored` with status `-` (cancelled) or as `Line`.
fn record_emitted(
    ctx: &StepCtx<'_>,
    c: &Candidate,
    cancelled: bool,
    full_body: Option<bool>,
    score: Option<f64>,
) -> Result<(), StepError> {
    if !cancelled {
        record_with(ctx, c, TrackerOutcome::Line, full_body, score, None, None)?;
        return Ok(());
    }
    if record_with(ctx, c, TrackerOutcome::Ignored, full_body, None, None, None)? {
        ctx.state().set_tracker_item_status(
            &c.source_kind,
            &c.source_key,
            &c.item_id,
            Some('-'),
        )?;
    }
    Ok(())
}

fn emit_inner(
    ctx: &mut StepCtx<'_>,
    c: &Candidate,
    full_body: Option<bool>,
    cancelled: bool,
    out_paths: &mut Vec<String>,
) -> Result<Emitted, StepError> {
    let known = ctx
        .state()
        .tracker_item(&c.source_kind, &c.source_key, &c.item_id)?
        .is_some();
    if known {
        return Ok(Emitted::AlreadyRecorded);
    }
    if ctx.config.pipelines().intake.mode == IntakeMode::View {
        // `[intake] mode = "view"`: record only; the `daily-intake` view surfaces the item.
        let score = if cancelled { None } else { score_item(ctx, c) };
        record_emitted(ctx, c, cancelled, full_body, score)?;
        return Ok(Emitted::Recorded);
    }
    let daily = daily_path(ctx)?;
    if let Some((bytes, _)) = ctx.read(&daily)?
        && !c.url.is_empty()
        && String::from_utf8_lossy(&bytes).contains(&c.url)
    {
        record_emitted(ctx, c, cancelled, full_body, None)?;
        return Ok(Emitted::Recovered);
    }
    let score = if cancelled { None } else { score_item(ctx, c) };
    let params = intake_capture(ctx.config, cancelled)?;
    let mut vars = ctx.vars.clone();
    vars.insert(
        "title".into(),
        Value::String(cv_ingest::tracker::line_title(&c.title)),
    );
    vars.insert("url".into(), Value::String(c.url.clone()));
    vars.insert("source".into(), Value::String(c.source_name.clone()));
    vars.insert(
        "score".into(),
        Value::String(score.map_or_else(String::new, score_text)),
    );
    let mut sub = ctx.with_vars(&vars);
    let o = capture::run(&params, &mut sub)?;
    let written = std::mem::take(&mut sub.written);
    ctx.written.extend(written);
    out_paths.extend(o.output_paths);
    #[cfg(test)]
    if hook::fail_now() {
        return Err(StepError::failed("injected failure after line write"));
    }
    record_emitted(ctx, c, cancelled, full_body, score)?;
    Ok(Emitted::Written)
}

/// `{{vars.score}}` text: integral scores without a fraction.
fn score_text(s: f64) -> String {
    if s.fract() == 0.0 && s.abs() < 1e15 {
        format!("{}", s as i64)
    } else {
        format!("{s}")
    }
}

/// Scores one **new** item with the `[scorer]` of `pipelines.toml` (WP-10). Never fails: any
/// scorer error (transport, non-2xx, bad body, timeout) is one `warn!` and `None`, so intake
/// proceeds unscored (invariant: a scorer failure never blocks intake; no breaker feed).
pub(crate) fn score_item(ctx: &StepCtx<'_>, c: &Candidate) -> Option<f64> {
    use cv_providers::web::scorer::{ImportanceScorer, ScoreItem, StubReason};
    static MISSING_MODEL_WARNED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let cfg = &ctx.config.pipelines().scorer;
    let (scorer, reason) = ImportanceScorer::from_config(cfg.url.as_deref(), cfg.model.as_deref());
    if reason == Some(StubReason::MissingModel)
        && !MISSING_MODEL_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        tracing::warn!("scorer: [scorer] url is set without `model`; using the stub scorer");
    }
    if scorer == ImportanceScorer::Stub {
        return None;
    }
    let item = ScoreItem {
        kind: &c.source_kind,
        source_name: &c.source_name,
        title: &c.title,
        url: &c.url,
    };
    let client = match super::web::client() {
        Ok(cl) => cl,
        Err(e) => {
            tracing::warn!(error = %e, "scorer: no http client; item unscored");
            return None;
        }
    };
    match block_on(scorer.score(client, &item)) {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, item = %c.item_id, "scorer failed; item unscored");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, item = %c.item_id, "scorer failed; item unscored");
            None
        }
    }
}

/// Fails a backfill item at [`hook::Point`] `$p` when a test asked for it.
macro_rules! hook_point {
    ($p:ident) => {
        #[cfg(test)]
        if $crate::steps::tracker::hook::stop_now($crate::steps::tracker::hook::Point::$p) {
            return Err(StepError::failed("injected stop"));
        }
    };
}
pub(crate) use hook_point;

/// Test hook: fail the run right after the n-th line write (before its record), or one backfill
/// item at a named point.
#[cfg(test)]
pub(crate) mod hook {
    use std::cell::Cell;

    thread_local! {
        static LEFT: Cell<Option<usize>> = const { Cell::new(None) };
        static STOP: Cell<Option<Point>> = const { Cell::new(None) };
    }

    /// Where a backfill item can be stopped.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Point {
        Mark,
        Note,
        Admit,
    }

    /// Fail the next backfill item at `p`.
    pub(crate) fn stop_at(p: Point) {
        STOP.with(|s| s.set(Some(p)));
    }

    /// Whether to fail here (once).
    pub(super) fn stop_now(p: Point) -> bool {
        STOP.with(|s| {
            let hit = s.get() == Some(p);
            if hit {
                s.set(None);
            }
            hit
        })
    }

    /// Fail after `n` more line writes (`None` = never).
    pub(crate) fn fail_after(n: Option<usize>) {
        LEFT.with(|l| l.set(n));
    }

    pub(super) fn fail_now() -> bool {
        LEFT.with(|l| match l.get() {
            Some(1) => {
                l.set(None);
                true
            }
            Some(n) => {
                l.set(Some(n.saturating_sub(1)));
                false
            }
            None => false,
        })
    }
}
