# Newsletter mail intake

cv reads newsletters from a **Maildir drop folder outside the vault** (plan `auto-intake-sprint`, decision D25). It never speaks IMAP or SMTP: an external fetcher, or you saving `.eml` files, fills the folder, and the `track-mail` action (every 15 minutes) turns each message into a note or supersedes an existing RSS stub with the full body. Nothing is fetched from the network by cv for mail.

## 1. Fill the Maildir

Pick a directory outside the vault, for example `~/Mail/newsletters`. cv scans `<maildir>/new/*` and loose `<maildir>/*.eml`. Either of these fills it.

### IMAP fetcher (automatic)

1. Use any IMAP-to-Maildir fetcher your mail provider supports (for example `isync`/`mbsync`, `offlineimap` or `getmail`). If your provider only exposes IMAP through a local bridge app, run that first.
2. Configure one IMAP account (host, port, username and password or app password, TLS settings as your provider documents), a Maildir store at `~/Mail/newsletters`, and a channel that syncs only the newsletter folder (next section).
3. Run the fetcher from a systemd user timer (every 10 to 15 minutes). It writes new mail to `<maildir>/new/`.

### Saving `.eml` by hand (no fetcher)

In your mail client or your provider's web interface, export or drag out a newsletter as an `.eml` file and put it into `<maildir>/` (loose files are scanned). Useful when you only want a few paid issues.

## 2. A mail filter that routes newsletters to one folder

In your mail provider's filter settings, match the senders (or the `List-Id` / `List-Unsubscribe` header, when the publisher sets one), and move matches to a folder named `Newsletters` (optionally marking them read). Sync only that folder with your fetcher. Many ESPs omit `List-Id`, so match on `From`.

## 3. Turn it on

In `pipelines.toml` (see `config/examples/pipelines.toml`; leave `maildir` unset until the folder exists):

```toml
[mail]
enabled = true
maildir = "/home/you/Mail/newsletters"
processed = "cur"               # a handled new/ message moves to <maildir>/cur/<name>:2,S; loose files to <maildir>/processed/
watch = true                    # default: a dropped message enqueues track-mail as soon as it is fully written (no timer)
```

An empty `maildir` is "unset" and the step does nothing. Handled messages are moved, never deleted; an unparseable message stays where it is.

With `watch = true` (the default) the daemon watches `<maildir>` and `<maildir>/new` (non-recursive) and enqueues `track-mail` the moment a dropped message is ready, with no quiet window: a writer-finished event (a rename into place, which covers a browser `.part` → `.eml` and mbsync `tmp/` → `new/`, or a close-after-write) on a message whose bytes pass a structural completeness check (headers terminated, every MIME multipart closed by its `--boundary--` line, nested levels included). An incomplete message waits for its next event. The `track-mail` scan applies the same check to every candidate whatever triggered it: an incomplete message is left untouched in place (counted `incomplete`) and picked up by a later scan, so a complete message never gets a half-written neighbour consumed. The 15-minute schedule stays as the backstop, and a missing directory is logged once and left to the schedule until the config changes. Migration `0002-intake-followups` writes the explicit `watch = true` into an existing `[mail]` block.

### Mail saved on the replica

A message saved into the folder of the replica is handed to the hub, which makes the note; the replica processes no mail itself (D45). `[mail]` has to be on and `maildir` set on both hosts.

- Once a minute while the link is up, the replica sends each message that two passes in a row saw unchanged. Every loose `.eml` in the folder is taken, as is everything in `new/`.
- After the hub has a message, the replica moves its own copy on: a loose file to `<maildir>/processed/`, one from `new/` to the configured `processed` folder. Nothing is deleted on either host.
- `mail waiting: N` in `cv status` on the replica counts the messages still in its folder.
- A message the hub refuses or answers late stays and is tried again after 15 minutes. A message over 25 MiB is not sent and stays, as does one that is unreadable, incomplete or not a message.

## 4. Describe the senders: `[[publication]]` records

In `sources.toml` (editable in the Settings tab, Sources page, grouped by kind). One record describes one publication, and its newsletter is just its `from` / `list_id` matchers (plan `sources-publication-model`, D33):

```toml
[[publication]]
name = "Example Blog"
feeds = ["https://blog.example/feed"]   # the RSS feed; its stubs are superseded by the fuller email
from = ["writer@news.example"]          # exact address, or "@news.example" for a whole domain
# list_id = ["letter.news.example"]     # when the publisher sets List-Id
kind = "blog"                           # kinds.toml key for the captured note
tags = ["example"]
paywall_markers = ["Upgrade to read the rest"]
```

The legacy `[[newsletter]]` / `[[blog]]` / `[[serial]]` / `[[youtube]]` tables still load (folded into records by publication name) but are deprecated; `cv sources migrate [--dry-run]` rewrites them as `[[publication]]` records (migration `0041` does it for the live file, after a reconcile so mail keyed by an old newsletter name is re-keyed). A sender, list id, feed, host, prefix or channel id may belong to one record only: sharing one is a config error. A post's identity is `cv-publication:<record name>:<path>`, derived at match time and never stored, so the same post seen on the feed host, the custom domain and in the email is one note.

A record needs a `from`, a `list_id` or a `hosts` list to match mail (or a feed, prefix, channel id or author for the other paths). `hosts = ["letter.example"]` (kinds.toml `hosts` forms, `www.` ignored; plan round-11-feedback-todos Decision 7) files a web clip from that host as the row's `kind` with its publication, with no `[[blog]]` row needed; this is auto-file step (2b), after the `[[blog]]`-row host match and before kinds.toml `hosts`. A hosts-only row (e.g. a beehiiv publication clipped from the web) matches no mail. `works = true` on any sources row lists it in the Works view. Mail from a sender no row matches is still captured (source "unknown-sender") and left open in Intake; it is never dropped.

**Substack auto-match (plan `intake-followups-mail-youtube` WP-2).** Mail whose `List-Id` (else sender local part) is `<pub>.substack.com` needs no `from` / `list_id` on a record when a record's feed host is `<pub>.substack.com`: it behaves as a newsletter of kind `blog` named for that record, mirroring it (RSS supersede, the record's paywall markers). A record whose `from` / `list_id` matches always wins over the auto-match. To follow a Substack publication you only need a `[[publication]]` with `feeds = ["https://<pub>.substack.com/feed"]`.

**Body cleanup (WP-1).** Before the word count and the note are made, the markdown body is cleaned of newsletter chrome (`cv_ingest::mail::clean_body`): tracking redirects are unwrapped, `utm_*` parameters and tracking pixels dropped, share/like/restack rows and the unsubscribe footer removed. The paywall-marker verdict is taken on the body before cleanup, so removed chrome can never turn a partial message complete.

## Round 2: cleanup rules, canonical identity, publication (plan `intake-round-2-clean-dedupe-reading`)

**Cleanup rules (WP-1).** Besides the round-1 chrome, the cleanup drops CSS lines, spacer lines, referral blocks, and icon, pixel and avatar images (a markdown image whose decoded size is 64x64 or smaller in every known dimension, with its wrapping link). Post-body images and prose paragraphs are never touched, and the cleanup is idempotent. A localized `_attachments/…` image has no size in its markdown, so the reconcile re-clean decodes the file header from the vault (dimensions only) and hands that to the cleanup; remote images are judged by their URL and markup only.

**Canonical identity (WP-2).** A mail note's `source` (and `post-id`, when it has one) is one canonical post URL: the first link of the message with publication evidence (its host is the Substack host of the mail, or the `[[blog]]` row's host), rebased onto the blog row's host when there is one, and free of tracking (`token=`, `r=`, a JWT path segment, redirect and ESP hosts). An unproven or opaque link is never the identity; with none, the Message-ID stays the identity and no `source` is written. That is what lets a restack, redirect, `open.substack.com` or custom-domain link converge on the RSS note instead of creating a second one.

**`publication` (WP-3).** Every new blog, mail, YouTube and clip note carries `publication`, the name shown in the Reading List's Author column: the source row's optional `short`, else its name (`channel` for YouTube). Capture never overwrites an existing `publication`; the reconcile's publication phase does replace a different value when the note's `source` matches a record's URL prefix (see "Sources re-scan and publication overwrite" below).

**Reconcile repair phases (WP-6).** `cv intake reconcile [--dry-run]` also runs, after the backfill phases above (a dry run prints the same counts and writes nothing to the vault or `state.db`):

- **Re-clean r2** (`mail_recleaned_r2`, the round-1 `mail_recleaned` renamed): the re-clean above, now with the image-dimension hook.
- **Merge** (`dup_merged`, `dup_marked`, `dup_other`, `dup_distinct`, `dup_conflict`): a mail note whose canonical identity now matches a `via: rss` note is resolved against it by the supersede engine, and **only mail and RSS twins are merged**. A match with a clip or any other note is `dup_other` and untouched. The mail note moves to `.trash/` (recoverable) only when it is redundant, by the same rule as clip filing: the RSS note was replaced by the fuller mail body, or it was kept and already contains the mail body (containment at or above `[supersede] threshold_percent`). Otherwise both stay and the mail note gets `duplicate-of: [[<rss note>]]`. Before the trash, every tracker row pointing at the mail note is re-pointed to the surviving note and the survivor's rows are finalized on its resolved body, so an interrupted run never leaves a row pointing at a missing note and a rerun finishes the pair.
- **Publication** (`publication_backfilled`, `publication_overwritten`, `publication_no_row`, `publication_conflict`): over every indexed note outside `.trash/` that has a `source`. A `sources.toml` URL-prefix match on the `source` decides alone: it fills a blank `publication` and replaces a different non-blank one (`publication_overwritten`; a value already equal is left). Without a prefix match only a blank `publication` is filled, from the tracker row, else the work-record match, after `author` (`publication_no_row` counts a blank note with no decision); a host-only match never overwrites a non-blank value. Malformed frontmatter is left alone.

**Round 9 phases (plan `round-9-feedback-todos` WP-2).** The reconcile also runs:

- **Description repair** (`mail_description_repaired`): when the re-clean changes a body, `description` is recomputed from the cleaned body (its first 40 words, as capture does); a `description` that carries CSS (an `@media`/`@import`/`@font-face`/`@keyframes` at-rule, `!important`, or a `{ property: … }` block) is recomputed even when the body is already clean. Any other description is left.
- **RSS origin** (merge): a note with no `via: email` that a `blog` tracker row points at (pre-D25 RSS notes have no `via`) now counts as the RSS twin of a mail note.

The one-shot repairs these rounds also ran (mail re-key and token strip, forum post-id re-key, spurious forum `duplicate-of` removal, fanfic publication backfill) were retired by plan `tn-review-2026-10-23-remediation` (D-b) once their dry run reported zero; the merge now derives each mail note's canonical identity from its `.eml` directly.

**Round 10: per-sender boilerplate (plan `round-10-feedback-todos` WP-2).** Lines that recur across at least two messages of the same newsletter are boilerplate. Each newsletter keeps a learned line set in `state.db` (`mail_boilerplate`, counted once per Message-ID), built only from cleaned message bodies before any strip. New mail of a configured newsletter is learned and then stripped of its anchored head and tail boilerplate runs (a short gap of other lines is tolerated; mid-body repeats stay; a strip that would remove more than half of the body is skipped), and the word count and completeness see the stripped body. Mail from an unknown sender is neither learned nor stripped. The cleanup also drops semicolon-free minified CSS lines. The reconcile runs, right after the re-clean:

- **Boilerplate** (`bp_learned`, `bp_stripped`, `bp_guarded`, `bp_conflict`): seeds each newsletter's set from its processed `.eml` files (and, for a linked email note whose message is gone, from the note's current body, once), then strips every known-sender `via: email` note with it, written only on a change, with `description` recomputed. `bp_guarded` counts notes the half-body guard kept. A second run changes nothing.

Since plan `intake-removals-sources-rescan` (D34) the learned set is keyed by the publication record for every source kind, mail and RSS alike, and the reconcile also counts `bp_rss_learned`, `bp_rss_folded`, `bp_lines_folded`, `bp_lines_stripped`, `bp_lines_deleted`, `bp_notes_deleted`, `bp_lines_vetoed`, `bp_notes_vetoed`, `bp_publications` and `bp_label_unknown` (see "Removals review and the learning tiers" below).

Since 1.3.0 (D37) a line is learned and matched by a date-masked key: digit runs and English month and weekday names become placeholders, so a header or footer that carries the issue date recurs like any other line. `state.db` v21 clears the learned line and seen tables once, and the next reconcile re-seeds them; removal labels are kept.

A one-time deploy migration ran the reconcile once, then the localize folder backfills; a note excluded from the backfill before escaped-paren image URLs were matched (`\(`/`\)` in a remote image URL) gets one retry, every other excluded note stays excluded.

The historical same-id duplicates that are not a mail/RSS pair stay as they are. A one-time deploy migration also added the `tag = "clippings"` starter to `clip-images` and the Author column, `maxHeight = "none"` and numeric column widths to the Reading List view, then ran the reconcile once.

## What happens to a message

1. The post URL is looked for in the HTML (Substack `/p/<slug>`, `open.substack.com/pub/<pub>/p/<slug>`, "view in browser" links). ESP tracking redirects are unwrapped only when the target is in the URL itself; nothing is fetched.
2. The supersede engine resolves it against the vault by canonical URL, then by content containment within `[supersede] window_days` of the same source. A fuller email body replaces the RSS stub **in place** (path, links, `read` and your properties are kept; the old body is saved under the state dir's `superseded/`). A complete existing note stays.
3. Otherwise a new captured note is written (`via: email`). An email body is complete unless a paywall marker matches (an email never inherits the RSS stub's `complete`); a complete one is recorded done, so the Reading list owns it. Partial ones stay open in Intake.

Re-running is a no-op (the Message-ID is recorded).

## Backfill: `cv intake reconcile` (plan `intake-followups-mail-youtube` WP-5)

`cv intake reconcile [--dry-run]` also repairs mail already recorded. `--dry-run` prints every count and writes nothing; the output is aggregate `key=value` lines only.

- **Re-match** (`mail_*`): each message recorded under `unknown-sender` is found again by Message-ID in `<maildir>/<processed>/` and `<maildir>/processed/` (a file that is gone counts `mail_missing` and the row stays as it is). When the newsletter resolver (explicit row, else the Substack auto-match) now matches, the row is re-keyed to the newsletter's name (`mail_rematched`; a row already at that key absorbs the old row's missing fields, `mail_collisions`). The note gets the newsletter's kind and extra tags and is **not moved** (a note in another kind's folder counts `mail_folder_mismatch`), a paywall marker of the newsletter in the original body marks it `complete: false`, and the row is ticked only when the note is complete (`mail_ticked`). No note is ever created.
- **Re-clean**: every note with `via: email` has its body put through the same cleanup as new mail (frontmatter untouched, written only on a change, skipped when you edited the note meanwhile): `mail_recleaned_r2`, `mail_clean_unchanged`, `mail_clean_conflict`. A second run changes nothing.
- **YouTube** (`yt_*`): an open YouTube row ticks when its filed note is a clipping of that video with transcript text; a note that only embeds the video never does (`yt_no_evidence`).

The `.eml` files must still sit in the processed folders for the re-match; rows whose message is gone stay `unknown-sender`.

## Saving sources re-matches; Create Source from note (plan `sources-publication-model`, D33)

- **Reload-triggered re-match.** When the daemon's config watcher sees `sources.toml` change in a way that alters the records (a Settings save, a hand edit), it enqueues a sources-only run of `intake-reconcile` (job param `only = "sources"`): the unknown-sender re-match and the publication phase, without the other repairs. Mail that was `unknown-sender` because its sender had no record is re-keyed to the new record and its note gets the record's kind, tags and `publication`, with no manual reconcile. A save that lands while a re-match is already running is folded into that run and may not be picked up until the next save or a full `cv intake reconcile`.
- **Create Source from note.** The editor command on a captured note asks the daemon (`propose_source`) which publication already matches it, or builds a proposed record: name from the note's `publication` or site, kind from the note, host and prefix from `source`, and, for a `via: email` note, the sender and list id read from the retained message found by the note's `message-id`. When the message is no longer in the Maildir those fields are left empty and the proposal says so; they are never guessed from the tracker row's label. The proposal opens in Settings, Sources as an unsaved new record (or the existing record expanded); saving goes through the normal write and triggers the re-match above.
- **Older notes.** `cv run intake-frontmatter-backfill` (migration `0041` runs it once) sets `read: false` on every day-folder intake note lacking the key and `publication` where blank; this backfill never overwrites a non-blank `publication` (the reconcile's prefix-overwrite rule is separate). Migration `0042` is the later one-time run: it adds `intake-enrich-recover`, re-scans the sources, reconciles and runs the enrich recovery and backfill.

## Sources re-scan and publication overwrite (plan `intake-removals-sources-rescan`, D34)

`cv sources rescan [--dry-run]` runs the sources-only reconcile (job param `only = "sources"`: the unknown-sender re-match and the publication phase) on demand, waits for the job and prints the counts as `key=value` lines, like `cv intake reconcile`. Its publication phase follows the prefix-overwrite rule above: a note whose `source` matches a record's URL prefix gets that record's publication even when it holds another value (`publication_overwritten`); the dry run counts the same and writes nothing. A `sources.toml` change that lands while a re-match is already running now enqueues exactly one follow-up run (dedupe key `intake-reconcile:sources-next`) instead of being folded into the running one.

## Removals review and the learning tiers (D34)

- **Fold groups.** Every group of an enrichment fold (`> [!removed]-`) carries a metadata line, a standalone `%% cv-fold lines=N kind=<kind> at=… | <anchor text> %%` comment between `%% cv-enrich %%` and the callout (hidden in Reading). It records the group's kind (`sponsor`, `cta`, `chrome`, `footer`, or another span kind), the number of lines and a text-derived position anchor (after the Nth surviving line with that text, or at the start of the body). Folds written before this stay valid: they read as groups without a kind or anchor.
- **Resolve.** The daemon request `resolve_removals` (note id, base hash, a group or all groups or a body line range, Delete or Keep) rewrites the fold. Keep puts the group back at its anchor, or at the end of the body when the anchor no longer resolves; Delete removes it. Every refusal (stale hash, unknown group, bad range, a generated block) is a result that changes nothing. `next_fold_note` returns the next note (path order, wrapping) that still has a fold.
- **Label store.** Each deleted or kept line is recorded in `state.db` (schema v20, `removal_labels`: publication, kind, verdict `delete`/`keep`, origin `fold`/`selection`, the line and its normalised key). `cv removals export` prints the rows as JSON lines (daemon-free, read-only). Since 1.3.0 (D37) labels match by the date-masked key of the stored line, so a label on a dated line applies to the same line with another date; the stored key column stays the exact hash.
- **Learning tiers per publication** (mail and RSS, per normalised line; per date-masked line since 1.3.0, where a Keep also wins over a Delete on the same key): a **Keep** label vetoes everything (the line is never stripped or folded, even as a gap line in a run). A **Delete** label counts as boilerplate and is stripped outright inside an anchored head or tail run. **Recurrence alone** strips for mail (two messages, as before) and folds for RSS, as a `chrome` group at the head or a `footer` group at the tail, with no model call. The RSS threshold is at least 3 posts and at least 30 % of the record's learned items (mail and RSS items counted together). Learned sets are keyed by the publication record; an RSS post is recorded in the seen table as `rss:<post-id>`, so it never collides with a Message-ID. The half-body guard and the anchored-run rules are unchanged, and lines inside generated blocks (a legacy top block, inserted headings, the fold) are never learned, stripped or moved. RSS capture learns and folds before localize, lint and enrich; the reconcile seeds the same sets.
- **Media cleanup.** Deleting a group queues a job of the built-in `removals-media-cleanup` action (step `media_cleanup`; no live-config entry, never in the palette) for the managed media files the deleted lines linked. It trashes a file only when it is old enough (the configured `tidy` minimum age) and nothing else in the vault links to it (outcome vars `media_trashed`, `media_too_young`, `media_referenced`, `media_skipped`). It is a queued job and not part of the resolve request so the note write never waits on it and the write thread never enqueues; if the enqueue fails the reply says so and the write stands.
- **Editor.** In Reading, the first top-level removed callout of a note shows one row per group (kind, line count, first-line preview, Delete, Keep) above the fold's lines, and "Delete all" on the callout title; the controls save a dirty note first. Since 1.3.0 (D37) the fold is drawn collapsed, as its title, line count and "Delete all"; a click on the title expands it and shows the group rows (the state is per open document and resets on reopen). Palette commands, with no default key: `next_note_with_removals` (opens the next note that still has a fold) and `trim_selection.sponsor`, `trim_selection.cta`, `trim_selection.chrome`, `trim_selection.footer` (fold the selected body lines as removed, with that kind, and label them as deleted). In Reading the trim narrows to the selected text when it is found verbatim in a source line and otherwise takes the whole block, so it can widen to more lines than were selected. A note without a fold, and Source mode, show no controls. An older daemon answers "restart it after installing".
- **Accepted limits.** Only the first top-level fold of a note carries the controls (Delete all still resolves every group). RSS fold writes do not recompute `description` (mail still does). The fold-range writer used by the RSS learning writes one group per range, where the enrichment merges adjacent spans into one group.

## Transcript linking (D34)

A clip that duplicates a link-only tracker post (one `blog` tracker row, complete, `word_count` 0, free access, and a body that is one markdown link; the clip has at least 300 words) is the post's transcript instead of a duplicate. Capture puts the clip's body under one `## Transcript` section, sets `transcript-of: "[[post]]"` on the clip (and drops `duplicate-of`), files it as the YouTube long kind (default `transcript`), and sets `transcript: "[[clip]]"` on the post (adopting the clip's publication when the post has none). `transcript_refine` accepts a note with `transcript-of` even when its source is not YouTube. The reconcile's last phase (G, `transcript_linked`, `transcript_conflict`) repairs existing pairs the same way and completes an interrupted one; a clip that was enriched as a duplicate first loses the enrich pass's chapter headings (and a legacy top block) in that write (a `##` heading would end the section), and the repaired clip is then filed under the long kind through `file-as-kind`, so it is tagged, refined and enriched like a newly captured one; a second run changes nothing. A `## Transcript` section ends at the clip's first `#` or `##` heading, so a clip with headings of its own is refined only up to there. A `transcript-of` clip with a non-YouTube source is not in the enrich backfill's refine-pending set: the capture pipeline and the reconcile repair are the two paths that reach it. When the clip arrives first, the result is one note and no transcript restructuring.

## Enrich misses, the abstract strip and deletion (D34, D37)

An enrich of a long note (at least 150 words) is a miss only when the model's reply asked for anchors and none of them resolved or matched the note's existing fold: the note is not stamped `enriched` and `enrich-miss` counts up; a later success removes it. A long note the model finds nothing to change in is stamped, and a note under 150 words is never a miss. `intake-enrich-backfill` holds back unenriched notes at 3 misses (`miss_capped`); notes picked for a refine are not capped, and `force` ignores the count. Supersede drops `enriched`, `enrich-model` and `enrich-miss` with a replaced body (the measured cause of the 1.2.0 stamp defect).

Since 1.3.0 the enrich pass writes no `[!abstract]` block, and the prompt no longer asks for a summary, entities or key claims. Every enrich write removes a legacy block. The one-shot `intake-abstract-strip` action (step `intake_enrich`, `scope = "strip-top"`; counts `candidates`, `stripped`, `heading_restored`, `strip_conflict`) removes the block from every existing note with no model call; it matches only a managed-region block outside code fences, restores a missing `## Transcript` heading on a YouTube clip first, and a second run writes nothing. Recovery is retired: `scope = "recover"` is refused and the `intake-enrich-recover` action is gone (migrations `0042` and `0043` added and respelled it; `0044` removes it).

The step key `delete_confidence` (a number from 0.0 to 1.0; default 0 = off; anything else is a config error) turns deletion on. With it on, a run of lines that would be folded is deleted with no copy kept when every line in it is claimed only by model spans whose confidence is valid and at or over the value. A run folds as before when any of its lines is claimed by `content_ends_after` or a recurring banner, has a missing or malformed confidence, sits in a code fence, carries a Keep label for the note's publication, or has the text of an earlier fold group's anchor. The half-body guard counts deleted and folded lines together; outcome vars `lines_deleted` and `spans_deleted` report it; a daemon-derived mail `description` is recomputed after a deletion and an authored one is left alone. **It ships off and nothing sets it:** the model put every span at 0.95 or higher in the validation run, so its confidence does not separate content from boilerplate (D37, `docs/spikes/removal-tiers/WP-1-FINDINGS.md`). Do not set it against the model's own confidence.

Migration `0044` applies the prompt change to the live `Intake Enrich.md` as four anchored hunks (all or nothing, together with the `actions.toml` edit), removes `intake-enrich-recover`, adds `intake-abstract-strip`, then runs `cv sources rescan`, the strip (waiting up to `CV_0044_WAIT_SECS`, default 1200 s, for its job to finish) and `cv intake reconcile`.

## Stage report, match keys and learned hosts (plan `intake-foundations`, D39)

- **What is still pending.** `cv intake pending [--days N] [--verbose]` lists, for the intake notes created in the last N days (default 30), how many are done, pending, skipped, unfinished, failed or stuck at each stage. It reads the vault and the databases without the daemon and writes nothing. It reads the vault named by `CV_VAULT`; set it when the shell does not have it. `--verbose` adds one line per unfinished note.
- **One match rule.** A mail copy and an RSS copy of one post, a tracker row and its note, and two candidate duplicates are all compared by the same match keys: the canonical URL and its aliases (tracking parameters, a trailing slash, `open.substack.com` links, YouTube and X forms, arXiv `pdf` and `abs`), a YouTube video id, and the publication-scoped path when the host belongs to a publication. The ids stored in notes and tracker rows are not changed.
- **Learned hosts.** A newsletter whose feed is on one host and whose post links are on another (a Substack publication with a custom domain) no longer needs both hosts in `sources.toml`. The daemon learns the second host for the publication when a feed item's link is on a host other than the feed's, or when a matched sender's mail carries a post URL and the record has no feed. Once learned, the mail copy and the RSS copy of a post match in either arrival order.
- **Configured hosts win.** A host named by any record in `sources.toml` (a feed's host, a `hosts` entry, the host of a `prefix`) is never learned by any record, and a learned host is dropped when a later edit configures it. A learned host is used only where no configured prefix, host or author matches.
- **Where to see them.** Settings, Sources lists learned hosts per publication, read-only. To move a learned host to another publication, add it to that record's `hosts`.

## Stage jobs, the convergence sweep, retry and the publication tier (plan `intake-stage-jobs`, D40)

- **One job per stage.** A new clip, mail or feed note is worked by one job per stage (`stage-file`, `stage-localize`, `stage-describe`, `stage-yt-metadata`, `stage-yt-tidy`, `stage-refine`, `stage-enrich`, `stage-finalize`, `stage-index`), each started by the one admission step `intake_admit` when its prerequisites hold. A service that is down holds only its own stage, waiting; the other stages settle, and indexing runs on what is there and again after the late stage lands. The automatic `clip-enrich` / `intake-enrich` chain is gone; those actions stay for the manual backfill.
- **The sweep.** `intake-converge` runs every hour and once when the daemon starts. It picks up every intake note dated within `[intake_converge] window_days` (default 30, by the note's `created` value, else its day folder) that still has a stage to run, and starts at most `model_budget` (default 20) describe, refine and enrich jobs per sweep. Older notes stay with the manual backfill.
- **Failures and exhaustion.** An outage (a service that cannot be reached) is retried without limit and never counts. A real failure, or a run that left work, counts; after `attempt_cap` (default 3) the stage is exhausted and is not retried automatically. For image localizing, a host counts as down only when every download of the run failed to connect; a host that answers for some images, or stays dead past five tries, ends the stage as unfinished.
- **What you see.** `cv status` has one intake line (pending, waiting by service, failed, exhausted). `cv intake list` shows each row's note, status and a stage summary. In the editor, the focused intake note that is still unfinished shows a chip: running, waiting for a service, failed (with Retry), or pending.
- **Retry.** `cv intake retry <vault-path>` (or the chip's Retry) clears the note's recorded stage outcomes, exhausted ones included, and starts its next stages again. It is the only way to retry an exhausted stage.
- **Publication tier.** `tier` on a `[[publication]]` record in `sources.toml` is what you have bought: `free` (the default), `paid` or `founding`. An item whose known access is above the tier is closed as "not purchased": its tracker row is ticked and its stages are skipped. An item with unknown access is never closed, and a mail item takes the access of the feed item it matches. Nothing is fetched to decide. Settings, Sources has a tier picker.
- **Set the tier during the upgrade to 1.7, not before it.** Because the default is `free`, every open `paid` or `founding` item of a publication without a `tier` closes as not purchased at capture and at the next reconcile, and raising the tier later reopens nothing. A daemon older than 1.7.0 rejects the `tier` key and fails to load `sources.toml` on its next reload, so do not add it while the old daemon runs. Set `tier = "paid"` (or `"founding"`) on every publication you subscribe to while the daemon is stopped: from a migration in `CV_MIGRATIONS_DIR` (it runs in the stopped phase of `./install.sh`), or by hand between stopping the old daemon and starting the new one. Once 1.7 runs, edit it freely or use the tier picker. Legacy `[[blog]]` and `[[newsletter]]` tables cannot carry a tier and count as `free`. To undo one note, run `cv intake retry` on it: its skips are cleared, its tracker rows stay ticked.
- **The daily guarded reconcile.** `intake-reconcile-guarded` runs every day at 05:00. When a mail copy would replace its RSS copy, it does so only if both bodies are contained in the one that survives; otherwise the pair is marked `duplicate-of` and both notes stay. `cv intake reconcile` stays unguarded and runs only when you start it.
