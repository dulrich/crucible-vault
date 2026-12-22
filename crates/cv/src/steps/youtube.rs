//! `yt_metadata` and `yt_channel_enrich` (plan `v0-automation-pipelines` WP-4): YouTube metadata
//! notes under `_yt_metadata/`.
//!
//! Ports `https://github.com/dulrich/obsidian-crucible/blob/master/src/orchestration/utils/youtubeApi.ts`
//! (`ingestYoutubeVideoMetadata :547-568`, `ensureMetadataNote :483-529`, `linkMetadataToNote
//! :666-676`, `resolveChannelFolder :388-406`, `ensureChannelAboutNote :800-850`) and the chain
//! in `workflows/YoutubeMetadataFetchWorkflow.ts:33-72,134-155`. Dropped as Obsidian-induced: the
//! note/resource locks (the job's resource keys + the single writer's exact-name absence check
//! replace them) and the metadata-cache reads (the note is read directly).
//!
//! `yt_metadata` outcome vars: `video_id`, `channel_id`, `metadata_path`, `created`, `tombstone`,
//! `linked`. `yt_metadata` also fills the clip's blank `publication` from the metadata note (plan
//! round-19-yt-cleanup-intake WP-2). `yt_channel_enrich` runs only when `pipelines.toml` `[youtube] channel_enrich` is on
//! and (`force` or the previous step set `created = true`).

use cv_actions::{ConfigSet, StepKind};
use cv_ingest::youtube::{
    ChannelMeta, VideoMeta, channel_about_note, metadata_note, tombstone_note,
};
use cv_note::FrontmatterDoc;
use cv_providers::web::FetchError;
use cv_providers::web::youtube::{self as api, YoutubeApi};
use cv_state::FailureReason;
use cv_text::slugify;
use serde::Serialize;
use serde_json::Value;

use super::metadata::{Ensured, MetadataKind, iso_now, link_metadata, str_prop};
use super::params::{check_keys, check_placeholders, expand, get_bool, get_str};
use super::web::{block_on, client, create_or_found, find_in_subfolders, record_usage, secret};
use super::{StepCtx, StepError, StepModule, StepOutcome};

/// The secret name (env var or `~/.config/crucible-vault/YOUTUBE_API_KEY`).
pub const API_KEY_SECRET: &str = "YOUTUBE_API_KEY";

const DEFAULT_MAX_AGE_DAYS: i64 = 30;

fn templated(t: &toml::Table, key: &str) -> Result<Option<String>, String> {
    let v = get_str(t, key)?;
    if let Some(s) = &v {
        check_placeholders(s)?;
    }
    Ok(v)
}

fn max_age(t: &toml::Table) -> Result<i64, String> {
    match t.get("max_age_days") {
        None => Ok(DEFAULT_MAX_AGE_DAYS),
        Some(toml::Value::Integer(n)) if *n > 0 => Ok(*n),
        Some(_) => Err("`max_age_days` must be a positive integer".into()),
    }
}

/// Parsed `yt_metadata` / `yt_channel_enrich` params.
pub(crate) enum Params {
    /// `yt_metadata`.
    Metadata { video_id: Option<String> },
    /// `yt_channel_enrich`.
    ChannelEnrich {
        channel_id: Option<String>,
        force: bool,
        max_age_days: i64,
        /// `linked_channel` (plan tn-review-2026-11-28-remediation WP-R6, A12): act on the
        /// channel the run's note links, whether or not this run created its metadata note.
        /// Absent: on exactly when the running action's stage marker is `yt_metadata`.
        linked_channel: Option<bool>,
    },
}

/// `yt_metadata` / `yt_channel_enrich` (unknown keys disarm, I5).
pub(crate) struct Youtube;

impl StepModule for Youtube {
    type Params = Params;

    fn hub_only(_: StepKind) -> bool {
        true
    }

    fn service_key(
        _: cv_actions::StepKind,
        _: &toml::Table,
        _: &cv_actions::ConfigSet,
    ) -> crate::steps::ServiceKey {
        Ok(Some(cv_providers::web::youtube::SERVICE.to_owned()))
    }

    fn parse(kind: StepKind, t: &toml::Table, _config: &ConfigSet) -> Result<Params, String> {
        check_keys(t, kind, kind.as_str())?;
        Ok(if kind == StepKind::YtChannelEnrich {
            Params::ChannelEnrich {
                channel_id: templated(t, "channel_id")?,
                force: get_bool(t, "force")?.unwrap_or(false),
                max_age_days: max_age(t)?,
                linked_channel: get_bool(t, "linked_channel")?,
            }
        } else {
            Params::Metadata {
                video_id: templated(t, "video_id")?,
            }
        })
    }

    fn run(p: Params, ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
        match p {
            Params::ChannelEnrich {
                channel_id,
                force,
                max_age_days,
                linked_channel,
            } => {
                let linked = follows_linked_channel(linked_channel, ctx.action);
                channel_enrich(channel_id.as_deref(), force, max_age_days, linked, ctx)
            }
            Params::Metadata { video_id } => metadata(video_id.as_deref(), ctx),
        }
    }
}

/// `yt_channel_enrich`'s `linked_channel`, resolved for `action`: the param, else whether
/// `action` runs as the `yt_metadata` stage body (its stage marker; today's rule, so a config
/// without the param keeps its behaviour).
pub(crate) fn follows_linked_channel(param: Option<bool>, action: &cv_actions::Action) -> bool {
    param.unwrap_or(action.stage == Some(cv_ingest::stage::Stage::YtMetadata))
}

impl Params {
    /// The resolved `linked_channel` of a `yt_channel_enrich` step under `action` (`false` for
    /// `yt_metadata`).
    #[cfg(test)]
    pub(crate) fn follows_linked_channel(&self, action: &cv_actions::Action) -> bool {
        match self {
            Params::ChannelEnrich { linked_channel, .. } => {
                follows_linked_channel(*linked_channel, action)
            }
            Params::Metadata { .. } => false,
        }
    }
}

/// `yt_channel_enrich` outcome vars.
#[derive(Serialize)]
struct EnrichVars {
    enriched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    about_path: Option<String>,
}

/// The YouTube [`MetadataKind`].
const KIND: MetadataKind = MetadataKind {
    id_var: "video_id",
    anchor: "yt-video-id",
    list_key: "yt-metadata",
    valid: |id| !id.is_empty() && !id.contains('/') && !id.contains(".."),
};

pub(crate) fn metadata_root(ctx: &StepCtx<'_>) -> String {
    ctx.config.pipelines().youtube.metadata_root().to_owned()
}

pub(crate) fn no_key() -> StepError {
    StepError::Failed {
        message: format!("YouTube Data API key missing (set {API_KEY_SECRET})"),
        reason: Some(FailureReason::NoApiKey),
    }
}

pub(crate) fn youtube() -> YoutubeApi {
    YoutubeApi::new(super::web::api_base(api::SERVICE, api::DEFAULT_BASE))
}

/// `resolveChannelFolder`: the `sources.toml` display name for a tracked channel, else the
/// channel title, else the channel id.
fn channel_folder(ctx: &StepCtx<'_>, channel_id: &str, title: &str) -> String {
    let tracked = ctx
        .config
        .sources()
        .by_channel(channel_id)
        .filter(|_| !channel_id.is_empty())
        .map(|r| slugify(&r.name))
        .filter(|s| !s.is_empty());
    tracked
        .or_else(|| Some(slugify(title)).filter(|s| !s.is_empty()))
        .or_else(|| Some(channel_id.to_owned()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "unknown-channel".to_owned())
}

/// What [`ensure_metadata_note`] adds to its [`Ensured`]: the created video's channel id, and
/// whether the YouTube API answered (a real attempt, plan intake-stage-jobs WP-3's breaker
/// credit).
#[derive(Default)]
struct Fetched {
    channel: Option<String>,
    attempted: bool,
}

/// Ensures the metadata note for `id` exists.
fn ensure_metadata_note(ctx: &mut StepCtx<'_>, id: &str) -> Result<Ensured<Fetched>, StepError> {
    if let Some((path, tombstone)) = find_metadata_note(ctx, id)? {
        return Ok(Ensured {
            path,
            created: false,
            tombstone,
            output: tombstone,
            extra: Fetched::default(),
        });
    }
    let key = secret(API_KEY_SECRET).ok_or_else(no_key)?;
    let c = client()?;
    let r = block_on(youtube().videos(c, &key, &[id]))?;
    let video = match r {
        Ok(items) => {
            record_usage(ctx, api::SERVICE, 1);
            items.into_iter().next()
        }
        Err(FetchError::NotFound { .. }) => {
            record_usage(ctx, api::SERVICE, 1);
            None
        }
        Err(e) => return Err(StepError::from_fetch(&e)),
    };
    let (path, created, tombstone, channel) = write_metadata_note(ctx, id, video, None)?;
    let output = created || tombstone;
    Ok(Ensured {
        path,
        created,
        tombstone,
        output,
        extra: Fetched {
            channel,
            attempted: true,
        },
    })
}

/// Finds an existing metadata note for `id`: `(path, tombstone)`.
pub(crate) fn find_metadata_note(
    ctx: &StepCtx<'_>,
    id: &str,
) -> Result<Option<(String, bool)>, StepError> {
    let root = metadata_root(ctx);
    Ok(
        find_in_subfolders(ctx, &root, &format!("{id}.md"))?.map(|p| {
            let tombstone = p.starts_with(&format!("{root}/_unavailable/"));
            (p, tombstone)
        }),
    )
}

/// The `publication` for a video fetched outside the tracker: the configured channel's
/// `publication_of` (matched by channel id), else the non-blank channel title.
fn untracked_publication(ctx: &StepCtx<'_>, meta: &VideoMeta) -> Option<String> {
    ctx.config
        .sources()
        .by_channel(&meta.channel_id)
        .filter(|_| !meta.channel_id.is_empty())
        .map(|r| r.publication().to_owned())
        .or_else(|| Some(meta.channel_title.trim().to_owned()))
        .filter(|p| !p.is_empty())
}

/// Writes the metadata note for `id` from an already fetched `videos.list` item (`None` = the
/// video is unavailable → tombstone), find-or-create, no refetch: `(path, created, tombstone,
/// channel_id)` (`channel_id` only when created). The tracker (WP-7) calls this with batched
/// results. `publication` is the tracked channel row's (`None` outside the tracker; plan
/// intake-round-2-clean-dedupe-reading WP-3).
pub(crate) fn write_metadata_note(
    ctx: &mut StepCtx<'_>,
    id: &str,
    video: Option<api::Video>,
    publication: Option<&str>,
) -> Result<(String, bool, bool, Option<String>), StepError> {
    let root = metadata_root(ctx);
    let Some(v) = video else {
        let path = format!("{root}/_unavailable/{id}.md");
        create_or_found(ctx, &path, tombstone_note(id, &iso_now()).into_bytes())?;
        return Ok((path, false, true, None));
    };
    let meta = VideoMeta {
        video_id: id.to_owned(),
        ..VideoMeta::from(v)
    };
    let folder = channel_folder(ctx, &meta.channel_id, &meta.channel_title);
    let path = format!("{root}/{folder}/{id}.md");
    // Untracked clip (plan intake-auto-enrich WP-4): the `sources.toml` channel's publication
    // when configured there, else the fetched channel name.
    let untracked = untracked_publication(ctx, &meta);
    let publication = publication.or(untracked.as_deref());
    let created = create_or_found(
        ctx,
        &path,
        metadata_note(&meta, &iso_now(), publication).into_bytes(),
    )?;
    let channel = Some(meta.channel_id).filter(|c| created && !c.is_empty());
    Ok((path, created, false, channel))
}

fn metadata(video_id: Option<&str>, ctx: &mut StepCtx<'_>) -> Result<StepOutcome, StepError> {
    let explicit = match video_id {
        Some(s) => expand(ctx, s)?.trim().to_owned(),
        None => String::new(),
    };
    let mut out = StepOutcome::default();
    let resolve = |doc: Option<&FrontmatterDoc>| {
        let id = if explicit.is_empty() {
            let from_prop = doc
                .and_then(|d| d.get(KIND.anchor).ok().flatten())
                .and_then(|v| str_prop(Some(v)));
            let from_source = || {
                doc.and_then(|d| str_prop(d.get("source").ok().flatten()))
                    .and_then(|s| cv_text::url_canon::extract_video_id_from_url(&s))
            };
            from_prop.or_else(from_source).unwrap_or_default()
        } else {
            explicit.clone()
        };
        (id, ())
    };
    let fetched = link_metadata(&KIND, ctx, &mut out, resolve, |ctx, id, ()| {
        ensure_metadata_note(ctx, id)
    })?
    .unwrap_or_default();
    // A YouTube API answer: a real attempt (plan intake-stage-jobs WP-3, the breaker credit).
    out.attempted = fetched.attempted;
    if let Some(c) = fetched.channel {
        out.vars.insert("channel_id".to_owned(), c.into());
    }
    fill_clip_publication(ctx, &mut out)?;
    Ok(out)
}

/// Plan round-19-yt-cleanup-intake WP-2: gives the clip (the active note) the `publication` of its
/// linked metadata note — that note's `publication` (the resolved one when `write_metadata_note`
/// created it), else its `channelTitle` — when the clip's own is absent or blank; a non-empty one
/// is never overwritten. A second CAS modify after the link write, rather than folding it into
/// the shared `link_metadata` (also used by the X metadata steps): one uniform path for a created,
/// found or already-linked metadata note. Tombstones carry no channel, so nothing is filled.
fn fill_clip_publication(ctx: &mut StepCtx<'_>, out: &mut StepOutcome) -> Result<(), StepError> {
    let Some(clip) = ctx.context.active_path.clone() else {
        return Ok(());
    };
    if out.vars.get("tombstone") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    let Some(Value::String(meta_path)) = out.vars.get("metadata_path").cloned() else {
        return Ok(());
    };
    if meta_path == clip {
        return Ok(());
    }
    let Some((bytes, _)) = ctx.read(&meta_path)? else {
        return Ok(());
    };
    let Some(publication) = metadata_publication(&String::from_utf8_lossy(&bytes)) else {
        return Ok(());
    };
    if ctx.read(&clip)?.is_none() {
        return Ok(());
    }
    let written = ctx.modify(&clip, |old| with_publication(old, &publication))?;
    if written.is_some() {
        out.push_output(clip);
    }
    Ok(())
}

/// A metadata note's publication: its `publication`, else its `channelTitle` (trimmed,
/// non-empty). Shared with the `yt_clip_tidy` backfill (plan round-19-yt-cleanup-intake WP-3).
pub(crate) fn metadata_publication(meta_text: &str) -> Option<String> {
    let meta = FrontmatterDoc::new(meta_text);
    ["publication", "channelTitle"]
        .into_iter()
        .find_map(|k| meta.get_str_trimmed(k).filter(|s| !s.is_empty()))
}

/// `note` with `publication` inserted after `author` when its own is absent or blank, else `None`
/// (a non-empty value is never overwritten). Shared with the `yt_clip_tidy` backfill.
pub(crate) fn with_publication(note: &str, publication: &str) -> Result<Option<String>, StepError> {
    let mut d = FrontmatterDoc::new(note);
    let blank = match d.get("publication") {
        Ok(None | Some(cv_note::JsValue::Null)) => true,
        Ok(Some(cv_note::JsValue::Str(s))) => s.trim().is_empty(),
        _ => false,
    };
    if !blank {
        return Ok(None);
    }
    d.insert_after(
        "author",
        "publication",
        &cv_note::JsValue::Str(publication.to_owned()),
    )?;
    Ok(Some(d.into_text()))
}

fn channel_enrich(
    channel_id: Option<&str>,
    force: bool,
    max_age_days: i64,
    linked: bool,
    ctx: &mut StepCtx<'_>,
) -> Result<StepOutcome, StepError> {
    let mut out = StepOutcome::default();
    out.set_vars(&EnrichVars {
        enriched: false,
        about_path: None,
    });
    let created = ctx.vars.get("created") == Some(&Value::Bool(true));
    // Plan intake-stage-jobs WP-3: with `linked` (the `yt_metadata` stage body's default) the step
    // acts whenever the stage's channel fact ([`channel_step_pending`]) can say pending — the
    // channel resolved from the linked metadata note, whether or not this run created it.
    // Without it: the created-note trigger.
    let stage_channel = if linked {
        stage_linked_channel(ctx)?
    } else {
        None
    };
    if !ctx.config.pipelines().youtube.channel_enrich
        || !(force || created || stage_channel.is_some())
    {
        return Ok(out);
    }
    let tpl = channel_id.unwrap_or("{vars.channel_id}");
    let mut channel_id = expand(ctx, tpl)?.trim().to_owned();
    if channel_id.is_empty()
        && let Some(c) = stage_channel
    {
        channel_id = c;
    }
    if channel_id.is_empty() || channel_id.contains('/') {
        return Ok(out);
    }
    let root = metadata_root(ctx);
    let existing = find_about(ctx, &root, &channel_id)?;
    if let Some((p, age_days)) = &existing
        && !force
        && age_days.is_some_and(|a| a < max_age_days)
    {
        out.set_vars(&EnrichVars {
            enriched: false,
            about_path: Some(p.clone()),
        });
        return Ok(out);
    }
    let key = secret(API_KEY_SECRET).ok_or_else(no_key)?;
    let c = client()?;
    let items = block_on(youtube().channels(c, &key, &[channel_id.as_str()]))?
        .map_err(|e| StepError::from_fetch(&e))?;
    out.attempted = true;
    record_usage(ctx, api::SERVICE, 1);
    let ch = items
        .into_iter()
        .next()
        .ok_or_else(|| StepError::failed(format!("YouTube channel {channel_id} not found")))?;
    let mut meta = ChannelMeta::from(ch);
    if meta.channel_id.is_empty() {
        meta.channel_id.clone_from(&channel_id);
    }
    let id = meta.channel_id.clone();
    let body = channel_about_note(&meta, &iso_now());
    // The about note is regenerated whole after the fetch: written through `modify` (SR7) so
    // the CAS hash is the one read now, not the one read before the round-trip.
    let path = match existing {
        Some((p, _)) => {
            ctx.modify(&p, |_| Ok(Some(body.clone())))?;
            p
        }
        None => {
            let p = format!("{root}/{}/about.md", channel_folder(ctx, &id, &meta.title));
            if ctx.read(&p)?.is_some() {
                ctx.modify(&p, |_| Ok(Some(body.clone())))?;
            } else {
                create_or_found(ctx, &p, body.into_bytes())?;
            }
            p
        }
    };
    out.push_output(path.clone());
    out.set_vars(&EnrichVars {
        enriched: true,
        about_path: Some(path),
    });
    Ok(out)
}

/// The channel the run's note links, read as [`channel_step_pending`] reads it: the previous
/// step's `metadata_path`, else the active note's `yt-metadata` links.
fn stage_linked_channel(ctx: &StepCtx<'_>) -> Result<Option<String>, StepError> {
    if let Some(p) = ctx.vars.get("metadata_path").and_then(Value::as_str)
        && let Some(c) = linked_channel(ctx.vault_root, p)
    {
        return Ok(Some(c));
    }
    let Some(path) = ctx.context.active_path.clone() else {
        return Ok(None);
    };
    let Some((bytes, _)) = ctx.read(&path)? else {
        return Ok(None);
    };
    let doc = FrontmatterDoc::new(String::from_utf8_lossy(&bytes).into_owned());
    Ok(doc
        .get_texts("yt-metadata")
        .iter()
        .find_map(|l| linked_channel(ctx.vault_root, l)))
}

/// The YtMetadata stage's channel fact (plan intake-stage-jobs WP-2), read without writing:
/// `pipelines.toml` `[youtube] channel_enrich` is on, the note's `yt-metadata` link (`link`)
/// resolves to a metadata note under `vault_root` naming a channel, and no channel about note for
/// that channel exists under the metadata root yet ([`ChannelAbouts`], read once per fact pass).
/// An unreadable metadata note, or a tombstone (no channel), is not pending.
pub(crate) fn channel_step_pending(
    config: &ConfigSet,
    vault_root: &std::path::Path,
    link: &str,
    abouts: &ChannelAbouts,
) -> bool {
    if !config.pipelines().youtube.channel_enrich {
        return false;
    }
    let Some(channel) = linked_channel(vault_root, link) else {
        return false;
    };
    let root = config.pipelines().youtube.metadata_root();
    !abouts.channels(vault_root, root).contains(channel.as_str())
}

/// The channel-to-about lookup of one fact pass (plan tn-review-2026-11-28-remediation WP-R5,
/// A1): the `channelId` of every readable channel about note under the metadata root, computed
/// on first use (one vault discovery) and reused for every note of the pass. An unreadable about
/// note names no channel.
#[derive(Debug, Default)]
pub(crate) struct ChannelAbouts(std::sync::OnceLock<std::collections::BTreeSet<String>>);

impl ChannelAbouts {
    fn channels(
        &self,
        vault_root: &std::path::Path,
        root: &str,
    ) -> &std::collections::BTreeSet<String> {
        self.0.get_or_init(|| {
            about_paths(vault_root, root)
                .into_iter()
                .filter_map(|p| std::fs::read_to_string(vault_root.join(p)).ok())
                .filter_map(|t| str_prop(FrontmatterDoc::new(t).get("channelId").ok().flatten()))
                .collect()
        })
    }
}

/// `<root>/<child>/about.md` for every child folder of metadata root `root`, in [`child_dirs`]
/// order (one discovery): the candidate order [`ChannelAbouts`] and [`find_about`] share.
///
/// [`child_dirs`]: super::util::child_dirs
fn about_paths(vault_root: &std::path::Path, root: &str) -> Vec<String> {
    let discovery = super::util::discover(vault_root);
    super::util::child_dirs(vault_root, root, discovery.as_ref())
        .into_iter()
        .map(|d| format!("{root}/{d}/about.md"))
        .collect()
}

/// The channel id the metadata note behind `link` (a `yt-metadata` value) names; `None` when the
/// link is blank, the note unreadable, or it names no channel (a tombstone).
pub(crate) fn linked_channel(vault_root: &std::path::Path, link: &str) -> Option<String> {
    let target = link
        .trim()
        .trim_start_matches("[[")
        .trim_end_matches("]]")
        .split(['|', '#'])
        .next()
        .unwrap_or_default()
        .trim();
    if target.is_empty() {
        return None;
    }
    let rel = if target.ends_with(".md") {
        target.to_owned()
    } else {
        format!("{target}.md")
    };
    let text = std::fs::read_to_string(vault_root.join(&rel)).ok()?;
    // A channel id the step cannot act on (`/`) is not pending either: fact and step agree.
    str_prop(FrontmatterDoc::new(text).get("channelId").ok().flatten())
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty() && !c.contains('/'))
}

/// `findExistingChannelAboutNote` + `channelAboutAgeMs`: `(path, age in whole days)`.
fn find_about(
    ctx: &StepCtx<'_>,
    root: &str,
    channel_id: &str,
) -> Result<Option<(String, Option<i64>)>, StepError> {
    for p in about_paths(ctx.vault_root, root) {
        let Some((bytes, _)) = ctx.read(&p)? else {
            continue;
        };
        let doc = FrontmatterDoc::new(String::from_utf8_lossy(&bytes).into_owned());
        if str_prop(doc.get("channelId").ok().flatten()).as_deref() != Some(channel_id) {
            continue;
        }
        let age = str_prop(doc.get("fetched_at").ok().flatten())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_days());
        return Ok(Some((p, age)));
    }
    Ok(None)
}

#[cfg(test)]
#[path = "youtube_tests.rs"]
mod tests;
