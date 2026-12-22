//! Step-kind schemas, part 2: agent, search, link/metadata, tracker and maintenance steps.

use super::*;

// ---------------------------------------------------------------------------------------------
// Step kinds, continued (`cv_actions::StepKind::ALL`)
// ---------------------------------------------------------------------------------------------

/// `agent` — `cv::steps::agent::parse` (`agent::StepParams`).
pub static AGENT: Record = Record {
    name: "agent",
    fields: &[
        field("agent", "Agent", "An agents.toml id", Node::Str).req(),
        field(
            "model",
            "Model",
            "provider:model or {param.NAME}; default: the agent's",
            Node::Str,
        )
        .hint(RefKind::ModelRef),
        field(
            "output_var",
            "Output var",
            "Var receiving the completion",
            Node::Str,
        )
        .dflt(D::Str("agent_output")),
        field(
            "max_tokens",
            "Max tokens",
            "Override of the agent's cap",
            POS_U32,
        ),
        field(
            "output",
            "Output",
            "replace: replace the note body",
            Node::Enum(&["var", "replace"]),
        )
        .dflt(D::Str("var")),
    ],
    rules: &[],
    summary: None,
};

/// `mark_forwarded` — `cv::steps::file::parse`.
pub static MARK_FORWARDED: Record = Record {
    name: "mark_forwarded",
    fields: &[
        PATH_FIELD,
        field("line", "Line", "0-based; default: the context line", UINT),
    ],
    rules: &[],
    summary: None,
};

/// `run_action` — `cv_actions::model::Step::from_table` and the `RunAction` step module in
/// `cv::steps` (the target must be a known action).
pub static RUN_ACTION: Record = Record {
    name: "run_action",
    fields: &[
        field("action", "Action", "Id of the child action", Node::Str).req(),
        field(
            "params",
            "Params",
            "Params passed to the child run",
            Node::FreeTable,
        ),
    ],
    rules: &[],
    summary: None,
};

const SEARCH_FIELDS: &[Field] = &[
    field(
        "embed",
        "Embedder",
        "provider:model from providers.toml; absent = lexical only",
        Node::Str,
    ),
    PATH_FIELD,
];

/// `search_upsert` — `cv::steps::search::parse` (keys via `cv::steps::params::check_keys`). Every value must be a non-empty string.
pub static SEARCH_UPSERT: Record = Record {
    name: "search_upsert",
    fields: SEARCH_FIELDS,
    rules: &[],
    summary: None,
};

/// `search_delete` — `cv::steps::search::parse`.
pub static SEARCH_DELETE: Record = Record {
    name: "search_delete",
    fields: SEARCH_FIELDS,
    rules: &[],
    summary: None,
};

/// `link_scan` — `crates/cv/src/steps/link_scan.rs` (`parse`; keys at `link_scan.rs` `KEYS`).
pub static LINK_SCAN: Record = Record {
    name: "link_scan",
    fields: &[
        field(
            "scope",
            "Scope",
            "note: the run's active note; vault: every indexed markdown note",
            Node::Enum(&["note", "vault"]),
        )
        .dflt(D::Str("note")),
        field(
            "exclude",
            "Exclude",
            "Folder prefixes never scanned",
            Node::StrList {
                scalar_ok: true,
                choices: &[],
            },
        )
        .dflt(D::StrList(&["_crucible"])),
    ],
    rules: &[],
    summary: None,
};

/// `yt_metadata` — `crates/cv/src/steps/youtube.rs` (`validate`; keys at `META_KEYS`).
pub static YT_METADATA: Record = Record {
    name: "yt_metadata",
    fields: &[field(
        "video_id",
        "Video id",
        "Placeholders ok; default: the note's yt-video-id, else the id in its source URL",
        Node::Str,
    )],
    rules: &[],
    summary: None,
};

/// `yt_channel_enrich` — `crates/cv/src/steps/youtube.rs` (`validate`; keys at `ENRICH_KEYS`).
pub static YT_CHANNEL_ENRICH: Record = Record {
    name: "yt_channel_enrich",
    fields: &[
        field(
            "channel_id",
            "Channel id",
            "Placeholders ok; default: the channel of a just-created metadata note",
            Node::Str,
        )
        .dflt(D::Str("{vars.channel_id}")),
        field(
            "force",
            "Force",
            "Refresh even when the metadata note was not just created / about.md is fresh",
            Node::Bool,
        )
        .dflt(D::Bool(false)),
        field(
            "max_age_days",
            "Max age (days)",
            "Refresh about.md older than this",
            POS_INT,
        )
        .dflt(D::Int(30)),
        field(
            "linked_channel",
            "Linked channel",
            "Act on the channel of the note's linked metadata note, created this run or not; unset: on when the action's stage is yt_metadata",
            Node::Bool,
        ),
    ],
    rules: &[],
    summary: None,
};

/// `x_discover` — `crates/cv/src/steps/x.rs` (`validate`; keys at `BATCH_KEYS`).
pub static X_DISCOVER: Record = Record {
    name: "x_discover",
    fields: &[field(
        "limit",
        "Limit",
        "Statuses ensured per run; the rest wait for the next run",
        POS_INT,
    )
    .dflt(D::Int(50))],
    rules: &[],
    summary: None,
};

/// `x_metadata` — `crates/cv/src/steps/x.rs` (`validate`; keys at `META_KEYS`).
pub static X_METADATA: Record = Record {
    name: "x_metadata",
    fields: &[field(
        "status_id",
        "Status id",
        "Placeholders ok; default: the note's x-status-id, else the status in its source URL",
        Node::Str,
    )],
    rules: &[],
    summary: None,
};

/// `x_backfill` — `crates/cv/src/steps/x.rs` (`validate`; keys at `BATCH_KEYS`).
pub static X_BACKFILL: Record = Record {
    name: "x_backfill",
    fields: &[field(
        "limit",
        "Limit",
        "Statuses ensured per run; the rest wait for the next run",
        POS_INT,
    )
    .dflt(D::Int(50))],
    rules: &[],
    summary: None,
};

/// `image_describe` — `crates/cv/src/steps/image_describe.rs` (`parse`; keys at
/// `image_describe.rs` `KEYS`).
pub static IMAGE_DESCRIBE: Record = Record {
    name: "image_describe",
    fields: &[
        field(
            "scope",
            "Scope",
            "note: the run's active note's images; vault: every indexed _MD5 image",
            Node::Enum(&["note", "vault"]),
        )
        .dflt(D::Str("note")),
        field(
            "limit",
            "Limit",
            "Images described per run; the rest wait for the next run",
            POS_INT,
        )
        .dflt(D::Int(100)),
        field(
            "prune_transient",
            "Prune transient",
            "First drop transient failed and degenerate vision records (backfill)",
            Node::Bool,
        )
        .dflt(D::Bool(false)),
    ],
    rules: &[],
    summary: None,
};

/// `track_youtube` — `crates/cv/src/steps/tracker/youtube.rs` (`limit`, `KEYS`).
pub static TRACK_YOUTUBE: Record = Record {
    name: "track_youtube",
    fields: &[field(
        "limit_per_source",
        "Limit per source",
        "Uploads fetched per channel each run (1-50, the feed window)",
        Node::Int {
            min: Some(1),
            max: Some(50),
        },
    )
    .dflt(D::Int(50))],
    rules: &[],
    summary: None,
};

/// `track_blogs` — `crates/cv/src/steps/tracker/blogs.rs` (no params; config from `pipelines.toml` `[blogs]` + `sources.toml` `[[blog]]`).
pub static TRACK_BLOGS: Record = Record {
    name: "track_blogs",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `tracker_seed` — `crates/cv/src/steps/tracker/seed.rs` (no params; the job params `before` and `apply` come from `cv tracker seed`).
pub static TRACKER_SEED: Record = Record {
    name: "tracker_seed",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `track_mail` — `crates/cv/src/steps/mail.rs` (no params; config from `pipelines.toml` `[mail]` + `sources.toml` `[[newsletter]]`).
pub static TRACK_MAIL: Record = Record {
    name: "track_mail",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `auto_file` — `crates/cv/src/steps/auto_file.rs` (no params; dedups the active clip through the supersede engine, then files it by kind).
pub static AUTO_FILE: Record = Record {
    name: "auto_file",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `intake_reconcile` — `crates/cv/src/steps/reconcile.rs` (`dry_run`, `guarded`; links NULL-path `note` rows, probes open blog rows, auto-ticks complete ones, finalizes youtube rows, re-matches unknown-sender mail, re-cleans email notes, seeds per-sender mail boilerplate and strips it from known-sender email notes).
pub static INTAKE_RECONCILE: Record = Record {
    name: "intake_reconcile",
    fields: &[field(
        "dry_run",
        "Dry run",
        "Compute every count but write nothing (a job param dry_run = true also turns it on)",
        Node::Bool,
    )
    .dflt(D::Bool(false)),
    field(
        "guarded",
        "Guarded",
        "Replace a twin's body and trash the mail note only when both bodies are contained in the surviving body; otherwise mark them as duplicates (the scheduled form; no job param sets it)",
        Node::Bool,
    )
    .dflt(D::Bool(false))],
    rules: &[],
    summary: None,
};

/// `intake_finalize` — `crates/cv/src/steps/intake_finalize.rs` (`path`; links and ticks the tracker rows a filed note satisfies).
pub static INTAKE_FINALIZE: Record = Record {
    name: "intake_finalize",
    fields: &[super::PATH_FIELD],
    rules: &[],
    summary: None,
};

/// `ignore_video` — `crates/cv/src/steps/ignore.rs` (`mode`, `KEYS`).
pub static IGNORE_VIDEO: Record = Record {
    name: "ignore_video",
    fields: &[field(
        "mode",
        "Mode",
        "auto: ignore the active metadata note's video when it is a short on an [ignore_shorts] channel; manual: always ignore it",
        Node::Enum(&["auto", "manual"]),
    )
    .dflt(D::Str("auto"))],
    rules: &[],
    summary: None,
};

/// `daily_brief` — `crates/cv/src/steps/daily_brief.rs` (no params: `pipelines.toml`
/// `[daily_brief]` configures it).
pub static DAILY_BRIEF: Record = Record {
    name: "daily_brief",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `cancel_source_intake` — `crates/cv/src/steps/cancel_source.rs` (`source`, required; cancels every open intake row of the one source it names, in state.db only).
pub static CANCEL_SOURCE_INTAKE: Record = Record {
    name: "cancel_source_intake",
    fields: &[field(
        "source",
        "Source",
        "A source key or name with open intake (placeholders ok, usually \"{param.source}\"); matched exactly, case-insensitively; an ambiguous name fails",
        Node::Str,
    )
    .req()],
    rules: &[],
    summary: None,
};

/// `dupes_resolve` — `crates/cv/src/steps/dupes_resolve.rs` (no step params; job params `keep`, `other`, `verdict` = `not-duplicates` | `keep`).
pub static DUPES_RESOLVE: Record = Record {
    name: "dupes_resolve",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `dupes_scan` — `crates/cv/src/steps/dupes.rs` (`dry_run`; labels duplicate candidates, identity or shingle containment >= 0.7, in both notes' `possible-duplicate`).
pub static DUPES_SCAN: Record = Record {
    name: "dupes_scan",
    fields: &[field(
        "dry_run",
        "Dry run",
        "Compute every count but write nothing (a job param dry_run = true also turns it on)",
        Node::Bool,
    )
    .dflt(D::Bool(false))],
    rules: &[],
    summary: None,
};

/// `tidy` — `crates/cv/src/steps/tidy.rs` (`min_age_hours`; the trash location and retention come from `vault.toml`).
pub static TIDY: Record = Record {
    name: "tidy",
    fields: &[field(
        "min_age_hours",
        "Minimum age (hours)",
        "An orphaned attachment is trashed only when its file is at least this old",
        Node::Int {
            min: Some(1),
            max: None,
        },
    )
    .dflt(D::Int(24))],
    rules: &[],
    summary: None,
};

/// `intake_enrich` — `crates/cv/src/steps/intake_enrich.rs` (`parse`; plan `intake-auto-enrich` WP-3).
pub static INTAKE_ENRICH: Record = Record {
    name: "intake_enrich",
    fields: &[
        field(
            "scope",
            "Scope",
            "note: enrich the run's active note; backfill: enqueue the newest unenriched intake notes; strip-top: remove the legacy `[!abstract]` top block from every note carrying one (no model call, no enqueue)",
            Node::Enum(&["note", "backfill", "strip-top"]),
        )
        .dflt(D::Str("note")),
        field(
            "force",
            "Force",
            "Re-run on a note that already carries `enriched` (a job param `force` wins)",
            Node::Bool,
        )
        .dflt(D::Bool(false)),
        field(
            "agent",
            "Agent",
            "The agents.toml id that returns the enrich JSON",
            Node::Str,
        )
        .dflt(D::Str("intake-enrich")),
        field(
            "limit",
            "Limit",
            "Backfill: notes enqueued per run (newest first)",
            POS_INT,
        )
        .dflt(D::Int(20)),
        field(
            "delete_confidence",
            "Delete confidence",
            "Spans the model rates at or over this confidence are deleted instead of folded; 0 = off (plan abstract-removal-confidence-deletion WP-3)",
            Node::Float {
                min: Some(0.0),
                max: Some(1.0),
            },
        )
        .dflt(D::Float(0.0)),
    ],
    rules: &[],
    summary: None,
};

/// `yt_clip_tidy` — `crates/cv/src/steps/yt_clip_tidy.rs` (`parse`; plan `round-19-yt-cleanup-intake` WP-2, backfill scope WP-3).
pub static YT_CLIP_TIDY: Record = Record {
    name: "yt_clip_tidy",
    fields: &[
        field(
            "scope",
            "Scope",
            "note: tidy the run's active note; backfill: tidy, clean and fill publication on every indexed YouTube note",
            Node::Enum(&["note", "backfill"]),
        )
        .dflt(D::Str("note")),
        field(
            "dry_run",
            "Dry run",
            "Backfill only: compute every count but write nothing (a job param dry_run = true also turns it on)",
            Node::Bool,
        )
        .dflt(D::Bool(false)),
    ],
    rules: &[],
    summary: None,
};

/// `fanfic_title` — `crates/cv/src/steps/fanfic_title.rs` (`parse`; plan `round-23-daemon-memory-mail-enrich-fanfic` WP-5).
pub static FANFIC_TITLE: Record = Record {
    name: "fanfic_title",
    fields: &[
        field(
            "scope",
            "Scope",
            "note: rename one note to `<story> - Chapter <n>`; backfill: rename every note tagged with `kind` not already in that shape",
            Node::Enum(&["note", "backfill"]),
        )
        .dflt(D::Str("note")),
        field(
            "kind",
            "Kind",
            "Note scope: the filed kind (usually {param.kind}), unset = always runs; backfill (required): the kind whose tagged notes are renamed",
            Node::Str,
        ),
        field(
            "match_kind",
            "Kind to rename",
            "Note scope (required): the step renames only when the filed kind equals this kind, e.g. a serial-fiction kind",
            Node::Str,
        ),
        field(
            "path",
            "Note path",
            "Note scope: the note to rename (e.g. {vars.moved_path}); default the active note",
            Node::Str,
        ),
        field(
            "dry_run",
            "Dry run",
            "Backfill only: count what would be renamed, write nothing (a job param dry_run wins)",
            Node::Bool,
        )
        .dflt(D::Bool(true)),
    ],
    rules: &[],
    summary: None,
};

/// `intake_frontmatter_backfill` — `crates/cv/src/steps/intake_frontmatter_backfill.rs` (`dry_run`; sets `read: false` and a blank `publication` on day-folder notes with a `post-id` or `message-id`, never overwriting).
pub static INTAKE_FRONTMATTER_BACKFILL: Record = Record {
    name: "intake_frontmatter_backfill",
    fields: &[field(
        "dry_run",
        "Dry run",
        "Compute every count but write nothing (a job param dry_run = true also turns it on)",
        Node::Bool,
    )
    .dflt(D::Bool(false))],
    rules: &[],
    summary: None,
};

/// `media_cleanup` — `crates/cv/src/steps/media_cleanup.rs` (no step params; the step of the built-in `removals-media-cleanup` action, plan `intake-removals-sources-rescan` WP-4, which reads the `paths` job param).
pub static MEDIA_CLEANUP: Record = Record {
    name: "media_cleanup",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `intake_admit` — `crates/cv/src/steps/intake_admit.rs` (no step params; admits the stage job of every admissible stage of the run's note, plan `intake-stage-jobs` WP-4).
pub static INTAKE_ADMIT: Record = Record {
    name: "intake_admit",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `intake_converge` — `crates/cv/src/steps/intake_converge.rs` (no step params; the convergence sweep: admits the stages of every in-window intake note, plan `intake-stage-jobs` WP-5).
pub static INTAKE_CONVERGE: Record = Record {
    name: "intake_converge",
    fields: &[],
    rules: &[],
    summary: None,
};

/// `removals_review` — `crates/cv/src/steps/removals_review.rs` (`parse`; plan `round-23-daemon-memory-mail-enrich-fanfic` WP-6).
pub static REMOVALS_REVIEW: Record = Record {
    name: "removals_review",
    fields: &[
        field(
            "mode",
            "Mode",
            "review: sample enrichment removals into `_crucible/reviews/removals-<date>.md`; score: read that note's ticks (outcome vars only, nothing written)",
            Node::Enum(&["review", "score"]),
        )
        .dflt(D::Str("review")),
        field(
            "limit",
            "Limit",
            "Review: removed spans sampled, stratified by intake type (a job param `limit` wins)",
            POS_INT,
        )
        .dflt(D::Int(100)),
        field(
            "seed",
            "Seed",
            "Review: sampling seed; the same seed over the same corpus reproduces the sample (a job param `seed` wins)",
            POS_INT,
        )
        .dflt(D::Int(1)),
        field(
            "overwrite",
            "Overwrite",
            "Review: replace an existing note of the same date, discarding its ticks (a job param `overwrite` wins)",
            Node::Bool,
        )
        .dflt(D::Bool(false)),
        field(
            "path",
            "Review note",
            "Score: the review note to read (a job param `path` wins); default the newest `_crucible/reviews/removals-*.md`",
            Node::Str,
        ),
    ],
    rules: &[],
    summary: None,
};

/// `transcript_refine` — `crates/cv/src/steps/transcript_refine.rs` (`parse`; plan `youtube-transcript-auto-refine` WP-1).
pub static TRANSCRIPT_REFINE: Record = Record {
    name: "transcript_refine",
    fields: &[field(
        "agent",
        "Agent",
        "The agents.toml id that refines one transcript chunk (it receives only the chunk text)",
        Node::Str,
    )
    .dflt(D::Str("transcript-refine"))],
    rules: &[],
    summary: None,
};
