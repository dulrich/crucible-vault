//! The intake note facts (plan `intake-stage-jobs` WP-2): the one builder that turns a note, the
//! index, `state.db`, `search.db` and the config into the [`cv_ingest::stage`] model's inputs.
//! The `cv intake pending` report, the runner's stage guard ([`crate::runner::ModelGuard`]), and
//! later admission and the convergence sweep all read stage states through it; nothing here
//! writes.
//!
//! - [`candidates`]: every intake note path in scope; [`windowed_candidates`]: those whose note
//!   date ([`intake_date_ms`]: `created`, else the day-folder date, never a file time) is inside
//!   the window (the one population the report and the convergence sweep iterate).
//! - [`note_view`]: one note's kind, id, [`NoteFacts`] and recorded outcomes ([`NoteView`]);
//!   [`NoteView::states`] judges them under an attempt cap ([`attempt_cap`], from config).
//!
//! **Facts**, per note: the remote image refs (`cv media audit`'s image embeds, as a set), the
//! `_MD5` image embeds and their `image_descriptions` records (a `failed` record is attempted),
//! the `yt-metadata` link and the channel step ([`crate::steps::youtube::channel_step_pending`]),
//! `transcript-of`, `enriched` and `enrich-miss`, the `## Transcript` eligibility
//! (`cv_ingest::transcript`), the `refined` tag, the `yt_clip_tidy` preamble shape,
//! `auto_file`'s own eligibility ([`crate::steps::auto_file::filing_pending`]), the finalize
//! step's read-only decision ([`crate::steps::intake_finalize::decide`]: empty → settled), and the
//! `index` fact: the note prepared exactly as the search feed prepares it, its hash compared
//! with `search.db`'s ([`IndexedHashes`]; skipped when the caller passes none).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;
use cv_actions::ConfigSet;
use cv_index::{LinkKind, Reader};
use cv_ingest::stage::{
    ImageRecord, IntakeKind, NoteFacts, Outcome, Stage, State, TrackerLink, stage_states,
};
use cv_note::FrontmatterDoc;
use cv_search::IndexedHashes;
use cv_search::prepare::localized_image_md5;
use cv_state::IntakeRead;

use crate::steps::intake_kind::{self, Kind};
use crate::steps::search::NotePrep;
use crate::steps::youtube::ChannelAbouts;

/// The attempt cap a failed or unfinished stage is exhausted at: `pipelines.toml`
/// `[intake_converge] attempt_cap` (plan `intake-stage-jobs` WP-5); every stage reader takes it.
#[must_use]
pub fn attempt_cap(config: &ConfigSet) -> u32 {
    config.pipelines().intake_converge.attempt_cap
}

/// The one fact source (plan tn-review-2026-11-28-remediation WP-R5, A1/A3): the derived read
/// handles a fact pass opens once (the index, current generation; `search.db`'s indexed hashes
/// when the caller wants the index fact) and the pass's channel-to-about lookup. The stage guard,
/// the stage recorder, `intake_admit`, the daemon's reads and `cv intake pending` all read notes
/// through it; [`FactSource::env`] adds the vault, the config and `state.db`, which the caller
/// holds only for the read.
///
/// **Error policy.** The source shares discovery and candidate order, never error handling: it
/// opens nothing itself, so each caller opens the index and `search.db` under its own policy
/// (fail, or read without the index fact) and decides what a failed [`note_view`] or
/// [`locate_job_note`] means for it (run the job, skip the record, fail the step, answer
/// `INTERNAL`). Inside a read, a vanished note is "no note" (`Ok(None)`); every other read error
/// is returned, except an unreadable channel about note, which names no channel.
pub struct FactSource {
    reader: Reader,
    indexed: Option<IndexedHashes>,
    abouts: ChannelAbouts,
}

impl FactSource {
    /// A source over the opened `reader` and, when given, `search.db`'s `indexed` hashes.
    #[must_use]
    pub fn new(reader: Reader, indexed: Option<IndexedHashes>) -> Self {
        Self {
            reader,
            indexed,
            abouts: ChannelAbouts::default(),
        }
    }

    /// The index.
    #[must_use]
    pub fn reader(&self) -> &Reader {
        &self.reader
    }

    /// The facts environment over the vault at `vault`, `config` and `state.db` (`None`: no
    /// image records, rows or outcomes).
    #[must_use]
    pub fn env<'a>(
        &'a self,
        vault: &'a Path,
        config: &'a ConfigSet,
        state: Option<&'a dyn IntakeRead>,
    ) -> FactEnv<'a> {
        FactEnv {
            vault,
            config,
            reader: &self.reader,
            state,
            indexed: self.indexed.as_ref(),
            abouts: &self.abouts,
        }
    }
}

/// Where the facts are read from ([`FactSource::env`]).
pub struct FactEnv<'a> {
    /// The vault root (notes are read from the filesystem).
    pub vault: &'a Path,
    /// The active config (`auto_file`'s kind rules, the finalize decision, the channel step).
    pub config: &'a ConfigSet,
    /// The index, current generation.
    pub reader: &'a Reader,
    /// `state.db`, when there is one (none: no image records, rows or outcomes).
    pub state: Option<&'a dyn IntakeRead>,
    /// `search.db`'s indexed hashes; `None` leaves the index fact unread (not current, no hash).
    pub indexed: Option<&'a IndexedHashes>,
    /// The pass's channel-to-about lookup.
    abouts: &'a ChannelAbouts,
}

/// Where a job's note is ([`locate_job_note`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JobNote {
    /// The note's current path: by the context's id when bound and live, else its active path.
    At(String),
    /// The context's id is retired: the note is gone.
    Gone,
    /// No id resolves and the context names no path.
    Unnamed,
}

/// The one id-to-path resolution of a job's note (the stage guard and the recorder): the
/// context's id when bound (a retired id is [`JobNote::Gone`], an unknown one falls back), else
/// its active path. A lookup error is returned; the caller decides (module error policy).
pub(crate) fn locate_job_note(
    db: &cv_state::StateDb,
    context: &cv_protocol::ActionContext,
) -> cv_state::Result<JobNote> {
    if let Some(id) = context.active_id {
        match db.note_id_locate(id)? {
            cv_protocol::NoteLocation::Live { path } => return Ok(JobNote::At(path)),
            cv_protocol::NoteLocation::Gone { .. } => return Ok(JobNote::Gone),
            cv_protocol::NoteLocation::Unknown => {}
        }
    }
    Ok(active_path_note(context))
}

/// The context's active path as a [`JobNote`] (no id lookup).
pub(crate) fn active_path_note(context: &cv_protocol::ActionContext) -> JobNote {
    context
        .active_path
        .clone()
        .map_or(JobNote::Unnamed, JobNote::At)
}

/// One intake note, as the model sees it.
#[derive(Debug, Clone)]
pub struct NoteView {
    /// The note's path.
    pub path: String,
    /// Its live note id, when bound.
    pub note_id: Option<cv_protocol::NoteId>,
    /// The facts.
    pub facts: NoteFacts,
    /// Its recorded stage outcomes.
    pub outcomes: Vec<Outcome>,
}

impl NoteView {
    /// The intake kind.
    #[must_use]
    pub fn kind(&self) -> IntakeKind {
        self.facts.kind
    }

    /// Every required stage's state under attempt cap `cap`.
    #[must_use]
    pub fn states(&self, cap: u32) -> Vec<(Stage, State)> {
        stage_states(&self.facts, &self.outcomes, cap)
    }
}

fn kind_of(k: Kind) -> IntakeKind {
    match k {
        Kind::Blog => IntakeKind::Blog,
        Kind::Mail => IntakeKind::Mail,
        Kind::Youtube => IntakeKind::Youtube,
        Kind::Clip => IntakeKind::Clip,
    }
}

/// Markdown notes outside `.trash/`, the index's skipped dirs and `_`/`.`-prefixed top folders.
#[must_use]
pub fn in_scope(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        && !cv_index::is_skipped_path(path)
        && path
            .split_once('/')
            .is_none_or(|(top, _)| !top.starts_with(['_', '.']))
        && !path.starts_with(['_', '.'])
}

/// Every in-scope note with a `post-id`, `message-id` or `source` property, in path order.
pub fn candidates(reader: &Reader) -> Result<Vec<String>> {
    let q = reader.query();
    let mut paths: BTreeSet<String> = q.md_paths_with_prop_key("post-id")?.into_iter().collect();
    paths.extend(q.md_paths_with_prop_key("message-id")?);
    paths.extend(q.md_props_with_key("source")?.into_iter().map(|r| r.path));
    Ok(paths.into_iter().filter(|p| in_scope(p)).collect())
}

/// A non-blank property's text.
pub(crate) fn text_prop(props: &[cv_index::PropRow], key: &str) -> Option<String> {
    props
        .iter()
        .find(|p| p.key == key)
        .filter(|p| !intake_kind::is_blank(&p.value))
        .map(|p| cv_index::prop_text(&p.value))
}

/// The frontmatter key `cv vault merge` writes on a conflict copy. The copy keeps the original's
/// `source` and `post-id`, so it is no intake note, no duplicate or source-match candidate, and
/// supersedes nothing.
pub(crate) const CONFLICT_KEY: &str = "conflict-of";

/// Whether the indexed properties are a conflict copy's: a non-blank [`CONFLICT_KEY`].
pub(crate) fn is_conflict_copy(props: &[cv_index::PropRow]) -> bool {
    text_prop(props, CONFLICT_KEY).is_some()
}

/// [`is_conflict_copy`] over a note's text, by the same blank rule; a malformed block has no
/// properties.
pub(crate) fn doc_is_conflict_copy(doc: &FrontmatterDoc) -> bool {
    doc.is_blank(CONFLICT_KEY).is_ok_and(|blank| !blank)
}

/// The intake kind of a note with properties `props` (`None`: not an intake note).
#[must_use]
pub fn intake_kind(props: &[cv_index::PropRow]) -> Option<IntakeKind> {
    let has = |k: &str| props.iter().any(|p| p.key == k);
    if !(has("post-id") || has("message-id") || has("source")) || is_conflict_copy(props) {
        return None;
    }
    let source = props
        .iter()
        .find(|p| p.key == "source")
        .map(|p| cv_index::prop_text(&p.value))
        .unwrap_or_default();
    Some(kind_of(intake_kind::classify(
        has("post-id"),
        has("message-id"),
        &source,
    )))
}

/// The model's outcomes of stored rows (`cv-state` already skips a row whose stage or outcome
/// name this build does not know).
#[must_use]
pub fn parse_outcomes(rows: &[cv_state::StageOutcomeRow]) -> Vec<Outcome> {
    rows.iter()
        .map(|r| Outcome {
            stage: r.stage,
            kind: r.outcome,
            reason: r.reason.clone(),
            attempts: r.attempts,
            fingerprint: r.fingerprint.clone(),
        })
        .collect()
}

/// The note at `path` as the model sees it; `None` when it is out of scope, not indexed, not an
/// intake note, or gone from the vault.
pub fn note_view(env: &FactEnv<'_>, path: &str) -> Result<Option<NoteView>> {
    if !in_scope(path) {
        return Ok(None);
    }
    let q = env.reader.query();
    if q.file(path)?.is_none() {
        return Ok(None);
    }
    let props = q.props(path)?;
    let Some(kind) = intake_kind(&props) else {
        return Ok(None);
    };
    let bytes = match std::fs::read(env.vault.join(path)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("reading {path}: {e}")),
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let facts = facts(env, path, kind, &text, &props, &q.outgoing(path)?)?;
    let note_id = match env.state {
        Some(s) => s.live_note_id(path)?,
        None => None,
    };
    let outcomes = match (env.state, note_id) {
        (Some(s), Some(id)) => parse_outcomes(&s.stage_outcomes_for(&[id])?),
        _ => Vec::new(),
    };
    Ok(Some(NoteView {
        path: path.to_owned(),
        note_id,
        facts,
        outcomes,
    }))
}

fn facts(
    env: &FactEnv<'_>,
    path: &str,
    kind: IntakeKind,
    text: &str,
    props: &[cv_index::PropRow],
    links: &[cv_index::LinkRow],
) -> Result<NoteFacts> {
    let mut f = NoteFacts::new(kind);
    let body = FrontmatterDoc::new(text).body().to_owned();
    f.awaiting_filing = matches!(kind, IntakeKind::Clip | IntakeKind::Youtube)
        && crate::steps::auto_file::filing_pending(env.config, path, text);
    f.remote_refs = crate::media_audit::remote_image_refs(text);
    let mut md5s = BTreeSet::new();
    for l in links {
        if !matches!(l.kind, LinkKind::Embed | LinkKind::MdImage) || l.external {
            continue;
        }
        let target = l.resolved_path.as_deref().unwrap_or(&l.target);
        if crate::media_audit::is_image_file(target)
            && let Some((md5, _)) = localized_image_md5(target)
        {
            md5s.insert(md5);
        }
    }
    let md5s: Vec<String> = md5s.into_iter().collect();
    let records = match env.state {
        Some(s) if !md5s.is_empty() => s.image_descriptions_for(&md5s)?,
        _ => Vec::new(),
    };
    f.images = md5s
        .iter()
        .map(|m| {
            let r = match records.iter().find(|r| &r.md5 == m) {
                None => ImageRecord::Missing,
                Some(r) if r.kind == "failed" => ImageRecord::Failed,
                Some(_) => ImageRecord::Described,
            };
            (m.clone(), r)
        })
        .collect();
    let metadata = text_prop(props, "yt-metadata");
    f.yt_metadata_linked = metadata.is_some();
    f.yt_channel_pending = metadata.as_deref().is_some_and(|l| {
        crate::steps::youtube::channel_step_pending(env.config, env.vault, l, env.abouts)
    });
    f.youtube_preamble = crate::steps::yt_clip_tidy::tidy(text).is_some();
    f.transcript_of = text_prop(props, "transcript-of").is_some();
    f.transcript_words = match cv_ingest::transcript::eligibility(&body) {
        cv_ingest::transcript::Eligibility::NoSection => None,
        e => Some(e.words()),
    };
    f.refined = crate::steps::transcript_refine::is_refined(text);
    f.enriched = text_prop(props, "enriched").is_some();
    f.enrich_miss = text_prop(props, "enrich-miss")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    f.tracker = match env.state {
        None => TrackerLink::NoRow,
        Some(s) => {
            let d = crate::steps::intake_finalize::decide(env.config, s, path, text, None)
                .map_err(|e| anyhow::anyhow!("finalize decision for {path}: {e}"))?;
            if d.rows.is_empty() {
                TrackerLink::NoRow
            } else if d.is_empty() {
                TrackerLink::Settled
            } else {
                TrackerLink::Pending
            }
        }
    };
    if let Some(indexed) = env.indexed {
        let vault = env.vault;
        let state = env.state;
        let prep = NotePrep::new(
            Box::new(move |p| match std::fs::read(vault.join(p)) {
                Ok(b) => Ok(Some(b)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(crate::steps::StepError::failed(e.to_string())),
            }),
            env.reader,
            Box::new(move |md5| {
                state
                    .and_then(|s| s.image_descriptions_for(&[md5.to_owned()]).ok())
                    .and_then(|mut v| v.pop())
            }),
        );
        if let Some(n) = prep
            .local_note(path)
            .map_err(|e| anyhow::anyhow!("preparing {path}: {e}"))?
        {
            f.index_current = indexed.is_current(&n.prepared);
            f.prepared_hash = n.prepared.content_hash;
        }
    }
    Ok(f)
}

/// The stages whose stage action resolves to a breaker key whose breaker is not closed: the
/// stages that wait behind an open breaker (Index's "held" fact).
pub(crate) fn held_stages(
    states: &[(Stage, State)],
    config: &ConfigSet,
    db: &cv_state::StateDb,
) -> Result<Vec<Stage>> {
    let mut held = Vec::new();
    for (s, _) in states {
        let key = config
            .armed(s.action_id())
            .and_then(|a| crate::steps::action_service_key(a, config).ok().flatten());
        if let Some(key) = key
            && db.service_health(&key)?.state != cv_protocol::BreakerState::Closed
        {
            held.push(*s);
        }
    }
    Ok(held)
}

/// The one admission decision (plan `intake-stage-jobs` WP-4), shared by the runner's stage guard
/// and the `intake_admit` step: every stage of `states` that [`cv_ingest::stage::admissible`]
/// admits now, with `held` read from breaker state ([`held_stages`]) and `active` the stages
/// whose job is queued or running (a held stage is never counted active). The guard passes no
/// active stages (per-note serialization: no other seam job of the note runs while it is
/// claimed).
pub(crate) fn admissible_now(
    states: &[(Stage, State)],
    config: &ConfigSet,
    db: &cv_state::StateDb,
    active: &[Stage],
) -> Result<Vec<Stage>> {
    let held = held_stages(states, config, db)?;
    let progress = cv_ingest::stage::Progress {
        active: active
            .iter()
            .copied()
            .filter(|s| !held.contains(s))
            .collect(),
        held,
    };
    Ok(states
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| cv_ingest::stage::admissible(states, *s, &progress))
        .collect())
}

/// One day in milliseconds.
pub(crate) const DAY_MS: i64 = 86_400_000;

/// The frontmatter key holding a note's creation date (the `lint` step's `created_key` default).
const CREATED_KEY: &str = "created";

/// A note's intake date (plan `intake-stage-jobs` WP-5, "the window is dated by the note, never
/// by the file"): its `created` value ([`parse_created_ms`]), else the date its day-folder path
/// carries (`<day folder>/YYYY-MM-DD…/…`, the first segment under `config.day_folder()`); `None`
/// when it has neither (outside every window). File times are never read.
#[must_use]
pub fn intake_date_ms(config: &ConfigSet, path: &str, props: &[cv_index::PropRow]) -> Option<i64> {
    if let Some(ms) = text_prop(props, CREATED_KEY).and_then(|v| parse_created_ms(&v)) {
        return Some(ms);
    }
    let day = config.day_folder();
    let rest = path.strip_prefix(day.as_str())?.strip_prefix('/')?;
    let (segment, _) = rest.split_once('/')?;
    parse_created_ms(segment.get(..10)?)
}

/// The start of a `days`-day window ending at `now_ms`.
#[must_use]
pub fn window_start(now_ms: i64, days: u32) -> i64 {
    now_ms.saturating_sub(i64::from(days).saturating_mul(DAY_MS))
}

/// [`candidates`] whose [`intake_date_ms`] is at or after `since_ms`, in path order: the one
/// population `cv intake pending` and the convergence sweep iterate.
pub fn windowed_candidates(
    reader: &Reader,
    config: &ConfigSet,
    since_ms: i64,
) -> Result<Vec<String>> {
    let q = reader.query();
    let mut out = Vec::new();
    for path in candidates(reader)? {
        let props = q.props(&path)?;
        if !is_conflict_copy(&props)
            && intake_date_ms(config, &path, &props).is_some_and(|d| d >= since_ms)
        {
            out.push(path);
        }
    }
    Ok(out)
}

/// A creation date as epoch milliseconds: `YYYY-MM-DD` (UTC midnight) optionally followed by
/// `T`/space and `HH:MM[:SS[.fff]]` and `Z` or `±HH[:MM]` (no offset is UTC). `None` for anything
/// else.
pub(crate) fn parse_created_ms(v: &str) -> Option<i64> {
    let v = v.trim().trim_matches(['"', '\'']);
    let num = |s: &str, n: usize| -> Option<i64> {
        (s.len() == n && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let date = v.get(..10)?;
    let (y, m, d) = (
        num(&date[..4], 4)?,
        num(&date[5..7], 2)?,
        num(&date[8..], 2)?,
    );
    if date.as_bytes()[4] != b'-'
        || date.as_bytes()[7] != b'-'
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&d)
    {
        return None;
    }
    let mut ms = cv_text::days_from_civil(y, m, d) * DAY_MS;
    let rest = &v[10..];
    if rest.is_empty() {
        return Some(ms);
    }
    let rest = rest.strip_prefix(['T', ' '])?;
    let t = rest.get(..5)?;
    let (hh, mm) = (num(&t[..2], 2)?, num(&t[3..], 2)?);
    if t.as_bytes()[2] != b':' || hh > 23 || mm > 59 {
        return None;
    }
    ms += (hh * 60 + mm) * 60_000;
    let mut tail = &rest[5..];
    if let Some(sec) = tail.strip_prefix(':') {
        let s = num(sec.get(..2)?, 2)?;
        if s > 60 {
            return None;
        }
        ms += s * 1000;
        tail = &sec[2..];
        if let Some(frac) = tail.strip_prefix('.') {
            let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            tail = &frac[digits..];
        }
    }
    match tail {
        "" | "Z" | "z" => Some(ms),
        _ => {
            let sign = match tail.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let off = &tail[1..];
            let (oh, om) = match off.len() {
                2 => (num(off, 2)?, 0),
                4 => (num(&off[..2], 2)?, num(&off[2..], 2)?),
                5 if off.as_bytes()[2] == b':' => (num(&off[..2], 2)?, num(&off[3..], 2)?),
                _ => return None,
            };
            Some(ms - sign * (oh * 60 + om) * 60_000)
        }
    }
}
