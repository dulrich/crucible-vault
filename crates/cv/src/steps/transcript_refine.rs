//! Step module `transcript_refine` (plan `youtube-transcript-auto-refine` WP-1, decision D30;
//! measurements in `docs/spikes/transcript-refine/FINDINGS.md`): refines a YouTube clip's
//! `## Transcript` section — timestamps and filler out, readable paragraphs, `###` chapter
//! headings — through the `transcript-refine` agent, ahead of `intake_enrich`.
//!
//! | key | values | default |
//! |---|---|---|
//! | `agent` | the `agents.toml` id that refines one chunk | `"transcript-refine"` |
//!
//! Runs on the run's active note only. In order: read the note and its CAS hash *before* the
//! model call; skip (`skipped` outcome var, no model call, no write) when `source` is not a
//! YouTube URL and the note carries no non-blank `transcript-of` (a link-only post's clipped
//! transcript, plan intake-removals-sources-rescan WP-8) (`"not youtube"`), the note carries the `refined` tag (`"already refined"` — the
//! manual `refine-transcript` action's convention), or it has no `## Transcript` text outside the
//! managed enrich blocks (`"no transcript"`), or that text is under
//! [`cv_ingest::transcript::MIN_REFINE_WORDS`] words (`"short transcript"`: a model answer to a
//! very short transcript fails retention, and there is little to clean). Otherwise [`cv_ingest::transcript`] chunks the
//! section (at most 12,000 words per call), each chunk goes through the `agent` step's provider
//! path (the same failure mapping: transport/5xx/429 → `Deferred`, truncation or an empty answer
//! → `Failed`) as the agent's `{{value}}` — the agent sees only the chunk text — and every answer
//! must keep [`cv_ingest::transcript::MIN_RETENTION`] of its chunk's words. Nothing is written
//! before every chunk passed.
//!
//! The write set, in order: the original note is copied to `_raw_transcript/<name>.md` (the
//! `copy` step's naming; a different file already there gets a `-2`…`-9` suffix, never an
//! overwrite), then the section body is replaced (the `## Transcript` heading line, the managed
//! enrich blocks and everything else stay byte-identical), the `raw-transcript` link,
//! `refine-model` and the `refined` tag are set, the `enriched` stamp is removed (plan
//! `tn-review-2026-11-04-remediation` Decision 5: the following `intake_enrich` re-enriches the
//! refined text), and the note is written with the hash read
//! *before* the model call (I2: an edit during the call is a conflict, never a clobber; the hash
//! is re-checked before the raw copy is created so a conflicted run leaves nothing behind).
//!
//! The step has no hold of its own: the editor hold on the active note is the *action's* opt-in
//! (`hold = true`, which requires `resources.note` and is a load error without it; the shipped
//! `clip-enrich` and `intake-enrich` actions set it). Without that opt-in a run holds only for the
//! `agent` + replace `capture` classification, which this step never matches. Either way the CAS
//! hash is the write-time protection.
//!
//! Outcome vars: `skipped`, `words_in`, `words_out`, `chunks`, `headings`.

use cv_actions::{ConfigSet, StepKind};
use cv_ingest::transcript::{self, Eligibility};
use cv_note::{FrontmatterDoc, JsValue};
use cv_providers::ProviderManager;
use cv_text::url_canon::is_youtube_video;
use serde::Serialize;

use super::agent;
use super::params::{check_keys, get_str};
use super::util::{has_tag, note_tags};
use super::{StepCtx, StepError, StepModule, StepOutcome};

const DEFAULT_AGENT: &str = "transcript-refine";
/// The tag a refined note carries (the manual action's `not_tag` guard).
pub(crate) const REFINED_TAG: &str = "refined";

/// Parsed step params.
#[derive(Debug, Clone)]
pub(crate) struct Params {
    agent: String,
    /// Sections under this many words are skipped: `transcript::MIN_REFINE_WORDS`, not a config
    /// key (the intake backfill applies the same floor); tests lower it.
    pub(crate) min_words: usize,
}

pub(crate) fn parse(t: &toml::Table) -> Result<Params, String> {
    check_keys(t, StepKind::TranscriptRefine, "transcript_refine")?;
    let agent = get_str(t, "agent")?.unwrap_or_else(|| DEFAULT_AGENT.to_owned());
    if agent.trim().is_empty() {
        return Err("transcript_refine step: `agent` is empty".into());
    }
    Ok(Params {
        agent: agent.trim().to_owned(),
        min_words: transcript::MIN_REFINE_WORDS,
    })
}

/// The `transcript_refine` step. Parsing checks only the step's own keys: the agent and provider
/// resolve at run time, so an unmigrated vault never disarms `clip-enrich`.
pub(crate) struct TranscriptRefine;

impl StepModule for TranscriptRefine {
    type Params = Params;

    fn hub_only(_: StepKind) -> bool {
        true
    }

    fn service_key(
        _: cv_actions::StepKind,
        t: &toml::Table,
        config: &cv_actions::ConfigSet,
    ) -> crate::steps::ServiceKey {
        service_key(t, config).map(Some)
    }

    fn parse(_: StepKind, t: &toml::Table, _config: &ConfigSet) -> Result<Params, String> {
        parse(t)
    }

    fn run(p: Params, ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        run_note(&p, ctx, agent::manager()?)
    }
}

/// Outcome vars.
#[derive(Serialize, Default)]
struct Vars {
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<&'static str>,
    words_in: usize,
    words_out: usize,
    chunks: usize,
    headings: usize,
}

fn skip(why: &'static str) -> StepOutcome {
    let mut out = StepOutcome::default();
    out.set_vars(&Vars {
        skipped: Some(why),
        ..Vars::default()
    });
    out
}

/// Whether `text` carries the `refined` tag (frontmatter or inline, the index's reading; a
/// nested `refined/x` counts like the manual guard's).
pub(crate) fn is_refined(text: &str) -> bool {
    has_tag(&note_tags(text), REFINED_TAG)
}

/// The step body, with the provider manager injected (tests pass one with a test secret source).
pub(crate) fn run_note(
    p: &Params,
    ctx: &mut StepCtx<'_>,
    mgr: &ProviderManager,
) -> Result<StepOutcome, StepError> {
    let path = ctx
        .context
        .active_path
        .clone()
        .ok_or_else(|| StepError::failed("transcript_refine: needs an active note"))?;
    // The hash is taken before the slow model call and used for the write (I2).
    let (bytes, hash) = ctx.read_required(&path)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| StepError::failed("transcript_refine: target note is not UTF-8"))?;
    let doc = FrontmatterDoc::new(text.as_str());
    let youtube = doc
        .get_str_trimmed("source")
        .is_some_and(|s| is_youtube_video(&s));
    // A link-only post's clipped transcript (`transcript-of`, plan intake-removals-sources-rescan
    // WP-8) is refined like a YouTube one.
    let transcript_of = doc.get_str_trimmed("transcript-of").is_some();
    if !youtube && !transcript_of {
        return Ok(skip("not youtube"));
    }
    if is_refined(&text) {
        return Ok(skip("already refined"));
    }
    let body = doc.body();
    let body_offset = text.len() - body.len();
    let (range, words_in) = match transcript::eligibility_at(body, p.min_words) {
        Eligibility::NoSection | Eligibility::Empty => return Ok(skip("no transcript")),
        Eligibility::Split { .. } => {
            return Err(StepError::failed(
                "transcript_refine: the transcript section is split by managed enrich blocks; not refined",
            ));
        }
        Eligibility::Short { .. } => return Ok(skip("short transcript")),
        Eligibility::Ready { range, words } => (range, words),
    };
    let original = &body[range.clone()];

    // One call per chunk; every answer is validated before anything is written.
    let chunks = transcript::chunks(original);
    let mut refined: Vec<String> = Vec::with_capacity(chunks.len());
    let mut model_ref = String::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let (answer, m) = refine_chunk(p, ctx, mgr, chunk)?;
        let (w_in, w_out) = (transcript::words(chunk), transcript::words(&answer));
        if !transcript::retention_ok(w_in, w_out) {
            return Err(StepError::failed(format!(
                "transcript_refine: agent {:?} answer for chunk {}/{} kept {w_out} of {w_in} words (floor {}); nothing written",
                p.agent,
                i + 1,
                chunks.len(),
                transcript::MIN_RETENTION
            )));
        }
        if model_ref.is_empty() {
            model_ref = m;
        }
        refined.push(answer);
    }
    let joined = refined.join("\n\n");
    let words_out = transcript::words(&joined);
    let headings = transcript::chapter_headings(&joined);

    let new_body = transcript::replace(body, &range, &joined);
    let new_text = format!("{}{new_body}", &text[..body_offset]);
    let mut doc = FrontmatterDoc::new(new_text);

    // The note must still be the one we read before the raw copy exists (a conflicted run
    // leaves nothing behind); the final CAS write below is the real guard.
    let (_, now) = ctx.read_required(&path)?;
    if now != hash {
        return Err(StepError::conflict());
    }
    let raw_path = save_raw(ctx, &path, text.as_bytes())?;
    let stem = raw_path.strip_suffix(".md").unwrap_or(&raw_path);
    let fm_err =
        |e: cv_note::FmError| StepError::failed(format!("transcript_refine: frontmatter: {e}"));
    doc.set("raw-transcript", &JsValue::Str(format!("[[{stem}]]")))
        .map_err(fm_err)?;
    if !model_ref.is_empty() {
        doc.set("refine-model", &JsValue::Str(model_ref))
            .map_err(fm_err)?;
    }
    doc.append_to_list("tags", &JsValue::Str(REFINED_TAG.to_owned()))
        .map_err(fm_err)?;
    // Decision 5: the refined text is not what was enriched, so the stamp goes in this same
    // write and the following `intake_enrich` re-enriches it (also across a checkpoint replay).
    super::enrich_stamp::clear(&mut doc).map_err(fm_err)?;
    ctx.write(&path, doc.into_text().into_bytes(), Some(hash))?;

    let mut out = StepOutcome::default();
    out.push_output(path);
    out.push_output(raw_path);
    out.attempted = true;
    out.set_vars(&Vars {
        skipped: None,
        words_in,
        words_out,
        chunks: chunks.len(),
        headings,
    });
    Ok(out)
}

/// One agent call whose `{{value}}` is `chunk` (the agent's `input` template is `{{value}}`), so
/// the model sees only that text. Returns the trimmed answer and `provider:model`.
fn refine_chunk(
    p: &Params,
    ctx: &StepCtx<'_>,
    mgr: &ProviderManager,
    chunk: &str,
) -> Result<(String, String), StepError> {
    let answer = agent::complete(ctx, mgr, &agent::var_params(&p.agent), Some(chunk))?;
    let reply = answer.text.trim();
    if reply.is_empty() {
        return Err(StepError::failed(format!(
            "transcript_refine: agent {:?} returned no text; nothing written",
            p.agent
        )));
    }
    Ok((reply.to_owned(), answer.model_ref()))
}

/// Copies the original note bytes to `<raw-transcript folder>/<name>.md` (`vault.toml` `[structure]
/// raw_transcript_folder`, default `_raw_transcript`; the `copy` step's naming) and
/// returns the vault path. An existing identical copy is reused; a different file there (an
/// earlier manual refine or an abandoned attempt) is never overwritten — the next free
/// `<stem>-2.md` … `<stem>-9.md` is used instead.
fn save_raw(ctx: &mut StepCtx<'_>, path: &str, original: &[u8]) -> Result<String, StepError> {
    let name = cv_text::vpath::basename(path);
    let stem = name.strip_suffix(".md").unwrap_or(name);
    let raw = ctx
        .config
        .vault()
        .structure
        .raw_transcript_folder()
        .to_owned();
    for n in 1..=9 {
        let candidate = if n == 1 {
            format!("{raw}/{stem}.md")
        } else {
            format!("{raw}/{stem}-{n}.md")
        };
        match ctx.read(&candidate)? {
            Some((existing, _)) if existing == original => return Ok(candidate),
            Some(_) => {}
            None => {
                ctx.create(&candidate, original.to_vec())?;
                return Ok(candidate);
            }
        }
    }
    Err(StepError::failed(
        "transcript_refine: no free raw-transcript name",
    ))
}

/// The breaker key of a `transcript_refine` step: its agent's default-model provider (what
/// [`agent::complete`] defers under; plan intake-stage-jobs WP-1).
pub(crate) fn service_key(t: &toml::Table, config: &ConfigSet) -> Result<String, String> {
    let p = parse(t)?;
    agent::default_service_key(config, &p.agent)
}
