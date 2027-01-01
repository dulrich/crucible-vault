# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## 1.16.2 — 2027-01-01

### Security

- `zbus` and `zbus_macros` 5.19.2 → 5.19.3 for RUSTSEC-2026-0752: a deadlock could stop a program that offers a D-Bus service from answering. The editor only calls other services, so it was not affected; no behaviour change.

## 1.16.1 — 2027-01-01

### Fixed

- In the edit view, parts of lines no longer pile up and flash above and below the text while scrolling. It happened on hosts where the editor draws without the GPU: a first or last line that was only partly in view was drawn past the text area, over the padding and the border, and was not cleared afterwards. Such a line is now cut at the text area. The multi-line field of the command palette had the same fault.

## 1.16.0 — 2027-01-01

### Added

- `cv tracker backfill --source <feed address> [--apply]` gives the older posts of one feed their text. It takes the posts the feed still lists that were recorded without a note, or whose note is only a stub of under 100 words, for a publication with `body = "page"` or `body = "full"`. A post without a note gets one in the day folder of its publish date. A stub is filled in place: its path, name, tags and `read` stay, and the old version is saved first. Both arrive ticked, with local images, and get the same model steps as new posts. Notes that already have the text are not changed. Ignored, paid and founding posts, posts whose access could not be looked up, and posts on another host than the feed are left out and counted.
- Without `--apply` the command is a dry run: it fetches the pages and prints the same counts as `key=value`, and writes no note and no tracker row. It runs on the hub only, and only if the `track-blogs` action is exactly its one step. An interrupted run is finished by the next one. The command waits 10 minutes; a longer job goes on, and the message says how to check it. No schedule runs it, and no config edit or migration is needed.

## 1.15.0 — 2027-01-01

### Added

- `body = "page"` on a publication in `sources.toml`, for a feed that carries only a teaser of public posts. The blog tracker then fetches the page of each new post and saves the whole text as a note, which is ticked as done like a post whose feed had the text. It takes the one `<main>` part of the page (else the one `<article>`), without navigation, and only if that has at least 100 words. A request that fails for a passing reason is repeated once; after that the post is a line with 🌐, as before, and no later run tries again. Paid and founding posts, posts whose access could not be looked up, and posts on another host than the feed are never fetched. The tracker's output counts `pages` and `page_failed`. On its first run a newly added feed with this setting fetches every post it lists; `cv tracker seed` skips the old ones.

### Changed

- Migration 0052 sets the body mode of three publications in `sources.toml`, once, on the hub, found by their feed address. By hand: add `body = "page"` to the `[[publication]]` records with the feeds `https://www.austinvernon.site/rss.xml` and `https://vickiboykis.com/index.xml`, and `body = "full"` to the one with `https://dylancastillo.co/index.xml`, whose feed has the whole text in its description. Daemons and editors before 1.15.0 do not know `page` and report a config error, so with a replica, upgrade the replica first.

## 1.14.5 — 2027-01-01

### Fixed

- A post, mail or clip with a text of under 4 words (a feed that delivers only "Read more") is no longer taken for a copy of another post that happens to have the same words. Until now no note was written for it, and its tracker row was linked to the note of the other post and could be ticked as done. It now gets a note of its own, which stays open when the post is known to be longer. Two copies of one post are still matched by their link, however short the text is.
- `cv intake reconcile` moves a blog row that is linked to the note of another post to its own note, and prints the number as `relinked`. It moves a row only when exactly one note has the link of the post and that note is neither a marked duplicate nor a transcript. The row keeps its tick. The scheduled reconcile does this too.

## 1.14.4 — 2027-01-01

### Changed

- The Access column of the daily intake view tells a public teaser from a paywall. A post whose feed has only a part of the text, and of which nothing says it is paid, shows 🌐 (read it on the site) instead of 🔒. Paid and founding posts keep 🔒, and so does an incomplete post whose access could not be looked up. Migration 0051 makes this edit in `views/daily-intake.toml`, in `[formulas]`, once, on the hub. By hand: replace `access = 'if(access == "paid" || access == "founding" || complete == false, "🔒", "")'` with `access = 'if(access == "paid" || access == "founding" || (complete == false && access == "unknown"), "🔒", if(complete == false, "🌐", ""))'`.

## 1.14.3 — 2026-12-31

### Fixed

- Mail of a Substack publication that has its feed on its own domain is now matched to that feed by the post link in its `List-Post` header, with no `list_id` line in `sources.toml`. Until now it was filed under `unknown-sender`, and the post came in a second time by feed. A `from` or `list_id` line and a feed on the `substack.com` host still win, and when two publications have a feed on the same host, the mail stays unmatched. `cv intake reconcile` applies this to mail that is already recorded: it can move old `unknown-sender` mail to its publication and merge a second copy or mark it as a duplicate.
- Mail of a publication with several feeds is filed under the feed on the host of its `List-Post` link, when none of the feeds is on the `substack.com` host. Before, it was filed under the first feed.

## 1.14.2 — 2026-12-31

### Security

- `zbus` 5.19.1 → 5.19.2, `zvariant` 5.15.0 → 5.15.2 and `zvariant_utils` 4.2.0 → 4.2.1 for RUSTSEC-2026-0740 and RUSTSEC-2026-0741: a D-Bus message could use up the editor's memory, cut it off from D-Bus or make it panic; no other behaviour change.

## 1.14.1 — 2026-12-29

### Security

- `zbus` 5.19.0 → 5.19.1 (and `zbus_macros` 5.19.0 → 5.19.2) for RUSTSEC-2026-0724: a message with an unknown header field could cut the editor off from D-Bus; no other behaviour change.

## 1.14.0 — 2026-12-28

### Added

- `cv intake restore-stripped [--dry-run]` puts back the article text that the old clean-up took from the start and the end of newsletter notes, from the saved messages. You start it by hand on the hub; a replica refuses it. Lines you deleted stay deleted, and images are not restored. When a note no longer lines up with its message, it is skipped and counted. Text you removed by hand at the start or end of a note leaves no record and can come back, so look at the dry run first. It has a socket request of its own, `restore_stripped`; an older daemon does not know it.

### Fixed

- The clean-up of newsletter mail no longer takes article text for boilerplate. A post that came both by feed and by mail was counted twice, so its own first and last lines looked like recurring ones. A line of a publication that also has feed posts now has to be in three learned items before it goes, instead of two; a new footer of such a publication therefore goes only after two or three issues.
- A line of 12 words or more next to a recurring header or footer is no longer removed along with it. It stays, with everything between it and the middle of the mail. Lines you marked Keep or Delete are treated as before.

## 1.13.0 — 2026-12-23

### Added

- Mail saved on a replica reaches the hub. Once a minute while the link is up, the replica sends each finished message in its `[mail]` folder with the new request `deliver_mail` and moves its own copy to `processed` once the hub has stored it. The hub makes the note as for its own mail. A message saved while the hub is away waits, one sent twice makes one note, and nothing is deleted on either host. `[mail]` must be on and `maildir` set on both. An older hub does not know the request, and the mail waits.
- `cv status` on a replica adds `mail waiting: N` to its `hub:` line, the number of messages still in its folder.

### Changed

- "File as kind" and `stage-finalize` run on a replica. Their step `intake_finalize` does nothing there instead of refusing the action, and the hub ticks the tracker row of the note.

## 1.12.1 — 2026-12-23

### Fixed

- Picking Med as the surround in Settings takes effect. Med is the default, so Settings removes the key from `editor.toml`, and the editor read a missing key as "keep the surround from before". A missing or unknown `surround` now means Med on every host. The one-time takeover of the surround from the local editor state is gone.

## 1.12.0 — 2026-12-23

### Added

- A provider model may declare `wire_ids`, two or more ids it is served under (chat only, not on `cli` providers). Calls alternate between them, and a call that meets a connect error, 401, 403, 429 or 5xx tries the next id inside the same concurrency slot; each switch is logged. A daemon older than this rejects the key and with it all of `providers.toml`.

### Notes

- Correction to 1.12.0, which shipped this without an entry: its deploy migration 0050 points the agents `[intake-enrich]` and `[transcript-refine]` at the new model `router:codex/gpt-6.1-terra`, whose `wire_ids` name both Codex logins. It changes nothing on a replica, whose config comes from the hub.

## 1.11.1 — 2026-12-23

### Added

- `./install.sh` asks in a terminal whether `cv` should open `obsidian://` links when another program or none does, and registers it on a yes. A "no" is recorded in the state directory (`no-obsidian-links`) and not asked again. A host where `cv` already has the links gets a rewritten entry on every run.
- On a replica `./install.sh` warns when the hub's daemon does not answer and names the usual reason: the hub's `authorized_keys` denies port forwarding for the replica's key. Up to now the install looked complete, because the forward's local socket exists even then.

### Fixed

- The `obsidian://` handler entry works with `xdg-open` on desktops it does not know, where the shipped `deploy/cv-uri.desktop` failed with a quoting error. The installer writes the entry now and the shipped file is gone.

- On the CPU renderer a change of the surround no longer flashes between the old and the new background, or stays on the old one (seen as Med looking like Dark). The renderer reused a buffer that still had the old background wherever the view drew nothing, most of all on the Settings tab. The view now paints the background of an opaque surround itself.

## 1.11.0 — 2026-12-23

### Added

- A replica reads what only its hub has over the hub's forwarded daemon socket, `CV_HUB_SOCKET` (an absolute path; read on a replica only): views of tracker items, the intake list, the stages of a note, image descriptions, learned publication hosts, search, and the tracker and intake counts of `cv status`. Setting the status of a tracker item goes to the hub too. No action or job is forwarded; hub-only runs stay refused. Notes are named by path between the two daemons, since note ids differ between hosts.
- Without its hub a replica answers at once instead of waiting: a tracker view repeats its last result since the daemon started, marked with its time (`stale_since_ms`); search uses the local full-text index, without snippets and headings (`offline`); the other requests above answer `UNAVAILABLE` with the reason. Open tracker views refresh when the hub is back. `cv status` on a replica prints a `hub:` line: reachable or why not, the last contact, and the number of removal verdicts that wait for delivery.
- Removal verdicts made on a replica are delivered to the hub, each stored there exactly once, also when either daemon stops or an answer is lost in between. Verdicts from before this version are delivered as well. `state.db` moves to schema version 23; an older daemon cannot open it afterwards.
- The editor on a replica shows a status item with the last sync, hub reachability and the number of conflict copies; it opens Settings → Status, which lists the copies. A repeated view result carries its time and its tracker status is read-only, an offline search says so, actions that run on the hub only are dimmed and refused before anything is saved, and the intake Retry button is not offered. `actions_list` marks such actions (`hub_only`).
- The editor reads learned publication hosts from the daemon instead of `state.db`, and asks for an image description again after the hub was not reachable.

### Fixed

- `cv jobs cancel` of a queued or running job no longer stops the daemon. The job was cancelled, but the daemon then waited for a lock it already held and answered no further request until it was restarted.
- The `vault-sync:` line of a tick that merged now also has the counts of the merge. It printed only those of the apply after it, so it said `0 conflict copies` when the merge had just made one.

## 1.10.0 — 2026-12-22

### Added

- `CV_ROLE=replica` in the daemon's environment makes it the daemon of a second host whose vault is synced with the hub's (unset or `hub`: as before). It implies `CV_AUTOMATION=off` and admits no intake stage. Actions with a model, tracker, mail, link, sweep, duplicate or clean-up step are refused before their first step, as are `intake retry`, tracker seeding and intake reconcile; search is keyword-only. `cv status` shows the role and the last sync and leaves out the tracker and intake counts. Removal verdicts apply as on the hub, but orphaned media is left to the hub's daily sweep.
- A note whose frontmatter has `conflict-of`, a conflict copy, is admitted to no intake stage, is never a candidate in the duplicate scan or in source matching, and supersedes no note.
- `deploy/sync/vault-sync.sh` with a 5-minute systemd timer keeps the vault repositories of two hosts in step: it commits local edits, fetches the other host's `master` and moves the vault through `cv vault apply`; a replica merges first, a hub only fast-forwards. It never pushes and prints counts only. `deploy/hub/vault-commit.sh` names the host's role (`CV_ROLE`) in its message and exits 75 while another process holds a git lock.
- `./install.sh --first-install --replica <ssh-alias>` sets a host up as a replica of the hub behind that ssh alias: the role, the 5-minute sync timer, and a unit that forwards the hub's daemon socket. It refuses before it builds or changes anything unless the vault's repository has exactly one git remote at that alias and already holds the hub's `master`. `./install.sh --hub-units` with `CV_SYNC_PEER=<remote name>` gives the hub the sync timer and disables the hourly commit; later runs keep that choice. Any other install leaves these units as they are.
- `cv vault merge <commit>` builds the merge of the vault repository's `HEAD` with another host's commit and prints the resulting commit id. It changes no ref, index or file and needs no daemon. Notes merge by frontmatter key and by line; where both sides changed the same thing, the other host's version stays and the local one is saved beside it as a conflict copy that carries `conflict-of`. Period notes keep the lines of both sides.
- `cv vault apply <commit>` moves the live vault and its repository from `HEAD` to a commit that descends from it, through the running daemon. Moved notes keep their id, and the changes start the same automation as edits made outside the daemon. It changes nothing while a changed path has uncommitted edits or is in use by a running job, off `master`, or during a merge or rebase; exit code 75 means try again later. An apply that a stopped daemon left half done is finished at the next start, and until then the hourly vault commit commits nothing.

## 1.9.1 — 2026-12-22

### Changed

- Migration 0049 gives the search embedder its own provider, `router-embed` (the same router and key as `router-oai`), and points both `search_upsert` embeds at it, so failures of other models on `router-oai` no longer hold search indexing. It also turns image descriptions off (`[image_describe] enabled = false`); they stay off until you turn them on again. The embed model id stays `bge-m3-f16`, so there is no rebuild or re-embed. A vault that already has a `router-embed` provider is not changed.

## 1.9.0 — 2026-12-21

### Added

- `./install.sh --first-install` sets up a host that has no `state.db` yet: it records the migrations the vault already carries (the `baseline` file of the migrations directory) without running them, installs and enables the unit, and holds automation off. `--daemon-only` installs `cv` without the editor, and `--automation off|on` writes or removes the drop-in that sets `CV_AUTOMATION=off`.
- `CV_AUTOMATION=off` in the daemon's environment holds everything the daemon starts on its own: schedules, event starters, the mail watch, the start-up sweep and the re-match after a `sources.toml` change. Runs you ask for still work, and jobs already queued or interrupted still finish. `cv status` prints `automation: off` while it is held. Unset or `on` changes nothing; any other value is an error.
- `cv tracker seed --before <time> [--apply]` starts the YouTube and blog trackers from a cutoff. It sorts what they would surface into already seen, older than the cutoff, new and undated, and writes a TSV of the new and undated items beside `state.db`. Without `--apply` it records nothing; with it, the older items are recorded as seen, so only the rest comes in. A source that cannot be read is listed, gets nothing recorded, and makes the command exit 1. Migration 0048 adds the `tracker-seed` action.
- `cv state snapshot <dest-dir>` writes a consistent copy of `state.db` to `<dest-dir>/state.db`, also while the daemon runs. A failed run keeps the previous copy, and the live database's own directory is refused.
- `./install.sh --hub-units` installs and enables two user timers: a daily `cv state snapshot` (into `CV_SNAPSHOT_DIR`, default `snapshot` under the state directory) and an hourly commit of the vault directory on the local `master` of the repository that holds it. The commit takes vault paths only, contacts no remote, and refuses while a merge, a rebase or an unmerged path is open. No other flag installs them.

### Changed

- The search refresh log and the `search_upsert` step outputs now count notes with no indexable content (an empty file, or frontmatter only) as `empty` instead of `missing_index`, so `missing_index` only reports real gaps. A report-only run still counts them as `missing_index`.
- Building no longer needs a `semsearch` checkout next to this one: cargo fetches it from its public `v0.3.2` release tag. `crucible-tui` is still cloned as a sibling for `ofm`.

## 1.8.0 — 2026-12-13

### Added

- `auth_header` is now accepted on `openai-compatible` providers (still rejected elsewhere): the key travels under that header, with no `Authorization: Bearer`, on every chat, embed, rerank and model-discovery request. Unset keeps the Bearer wire byte for byte.
- A declared provider model may set `wire_id`: the id sent to the server, while config, the picker and the search index keep the model's `id` (absent = `id`, unchanged wire).
- A provider that declares `models` offers only those ids in the model picker (`lookup_models` skips live discovery for it), so a gateway's full `/v1/models` listing never populates it; providers without declared models discover as before.

### Changed

- Migration 0047 moves every local model use behind the inference router (`:4813`) and retires the direct `local` provider: a new `router-oai` provider (OpenAI-compatible, `x-gateway-key`), both `search_upsert` embeds, transcript refinement (action choices and default, agent model) and image description. The search index's embedding space is kept (`bge-m3-f16` with `wire_id = "bge-m3"`), so search keeps its semantic branch with no rebuild or re-embed.

### Security

- tokio 1.53.2 → 1.53.3 (RUSTSEC-2026-0386; exact pins in `cv`, `editor`, `cv-providers`), rustix 1.1.5 → 1.1.6 (RUSTSEC-2026-0486); no behaviour change.

## 1.7.4 — 2026-12-11

### Security

- serde_json 1.0.154 → 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659); no behaviour change.

## 1.7.3 — 2026-12-07

### Fixed

- Views and the editor no longer keep showing a stale index after the daemon rebuilds its index on its own (for example after a `.gitignore` change in a hidden folder such as `.obsidian/`): every rebuild is now announced, so a daemon restart is no longer needed to recover.

## 1.7.2 — 2026-11-28

### Changed

- The socket protocol is now version 2: the `note_stages` and `intake_retry` requests address the note by its id, and `intake_list` items carry typed stage states. `cv`, the daemon and the editor must be upgraded together; a version-1 peer is refused at `hello`. The `cv intake` commands keep their arguments and output.
- `cv status` now answers its intake line from the last cached pass over the window and refreshes a stale pass in the background, so a status call no longer waits for that pass; `age_secs` reports how old the answered pass is. A failed refresh is logged and the previous pass keeps being served.

### Fixed

- The editor's intake chip now refreshes when a retry is answered while a stage read is still in flight; before, it kept showing the pre-retry state until the next five-second tick.
- A convergence sweep's model-stage budget now applies only to the notes that sweep started: a note started by an earlier sweep no longer draws on the next sweep's budget unless that sweep starts it again, as D40 specifies ("until the next sweep").
- Closing a note as not purchased is now all-or-nothing: its tracker rows are ticked and its stages recorded skipped in one transaction, so a failure part-way no longer leaves some rows ticked or some stages recorded.
- `cv intake retry` now clears the note's recorded stage outcomes in the same transaction that enqueues its admitting job, so a retry whose enqueue fails leaves those outcomes in place instead of clearing them.

## 1.7.1 — 2026-11-28

### Fixed

- The 1.7.0 upgrade note told you to add `tier` to `sources.toml` before running `./install.sh`. A daemon older than 1.7.0 rejects the `tier` key and fails to load `sources.toml` on its next reload, so the key must not be written while the old daemon runs. The note and `docs/mail-intake.md` now say to set it while the daemon is stopped during the upgrade. No code change.

## 1.7.0 — 2026-11-28

### Added

- Intake runs as one job per stage: nine `stage-*` actions (file, localize, describe, YouTube metadata, YouTube tidy, refine, enrich, finalize, index), marked by the new action key `stage`, each started by the one admission step `intake_admit` when its prerequisites hold. Stage jobs are keyed per note, serialized per note, tagged with their service, never failed for an outage, and settle without running when their stage is no longer runnable. A service that is down holds only its own stage (D40).
- `intake-converge`, the convergence sweep: hourly and once at daemon start, it admits the intake notes dated within `[intake_converge] window_days` (default 30, by the note's `created` value, else its day folder; no file-time fallback) that have a stage to run, with at most `model_budget` (default 20) model-stage jobs per sweep. `attempt_cap` (default 3) exhausts a stage after that many real failures or unfinished runs; outages are retried without a cap (D40).
- `cv intake retry <vault-path>`: clears the note's recorded stage outcomes, exhausted ones included, and admits its stages again; the only retry of an exhausted stage (D40).
- `tier` on `[[publication]]` (`free` default, `paid`, `founding`): an item whose known access is above the tier is closed as not purchased (row ticked, stages skipped); unknown access is never above a tier, and nothing is fetched. The close runs on the sources-only reconcile after a `sources.toml` change and on every full reconcile; raising a tier later reopens nothing. Settings, Sources has a tier picker (D40).
- `intake-reconcile-guarded`, scheduled daily at 05:00: the reconcile with the new `guarded` step param, under which a mail note replaces its RSS twin only when both bodies are contained in the surviving body; otherwise the pair is marked `duplicate-of` and both notes stay (D40).
- Read side: `cv intake list` shows the linked note, the row status and a stage summary; `cv status` has one intake line (pending, waiting by service, failed, exhausted); a `note_stages` request; the editor shows a stage chip on the focused unfinished intake note (running, waiting for a service, failed with Retry, else pending), refreshed every 5 s only while shown (D40).
- Migration `0045` updates the live `actions.toml` and `schedules.toml`: `file-as-kind`'s `clip-enrich` hand-off becomes `intake_admit` at the same step index (a queued job resumes into admission) and gains `stage = "auto_file"`, `clip-images` and `clip-auto-file` become admission, and the stage actions, `intake-converge` and `intake-reconcile-guarded` are added and scheduled.

### Changed

- **Set `tier` during the upgrade, not before it.** With the `free` default, every open `paid` or `founding` item of a publication without a `tier` closes as not purchased at capture and at the next reconcile, and a later raise reopens nothing. A daemon older than 1.7.0 rejects the `tier` key, so set `tier = "paid"` on subscribed publications while the daemon is stopped: from a migration in `CV_MIGRATIONS_DIR`, or by hand between stopping the old daemon and starting the new one (corrected in 1.7.1). Per-note undo is `cv intake retry` (the skips clear; the tracker rows stay ticked). Legacy `[[blog]]` / `[[newsletter]]` tables behave as `free`.
- No automatic path starts `clip-enrich` or `intake-enrich` any more; at start, before any claim, the daemon cancels their queued or interrupted automatic jobs (direct commands and the `intake-enrich-backfill` chain are kept). Both actions stay for the manual backfill (D40).
- The stage model is the authority jobs follow (amends D39): outcome rows gain `unfinished`; `exhausted` is its own state at the attempt cap and `stuck` means blocked by a failed or exhausted hard prerequisite; a failed or unfinished row with a stale fingerprint reads pending; Index's prerequisites are soft; AutoFile's evidence is `auto_file`'s own eligibility and Finalize's is the finalize step's decision being empty. `cv intake pending` reports exhausted and defaults its window to `window_days`. `state.db` `stage_outcomes.outcome` gains the value `unfinished`; no schema version change (D40).
- Localize as a stage defers as an outage only when every remote download of the run failed to connect (and the job is under five claims); a host that answers for some images, or stays dead, ends the stage unfinished and then exhausted instead of cycling the breaker. A throttled host still defers (D40).
- Create Source from a note proposes the work (story prefix and story name, no host).

## 1.6.0 — 2026-11-27

### Added

- `cv intake pending [--days N] [--verbose]`: a read-only, daemon-free report of the intake notes created in the last N days (default 30) by stage and state (done, pending, skipped, unfinished, failed, stuck). Done is judged from evidence in the note, so an enrich miss or a describe run that left images unattempted shows as unfinished (D39).
- Learned publication hosts: the daemon learns a publication's second host (a feed on one host whose post links are on another, or a matched sender's mail on a record with no feed), so the mail copy and the RSS copy of a post match in either arrival order without both hosts in `sources.toml`. A host named by any record's feed, `hosts` or `prefix` is never learned, and a learned host is dropped when a later edit configures it. Settings, Sources lists learned hosts read-only (D39).

### Changed

- One match rule at every intake matching site (supersede and its finalize fallback, `intake_finalize`, the reconcile's backfill and repair phases, `dupes-scan`): both sides are compared by the same match keys. Matching widens and never narrows. `dupes-scan` and finalize now match through canonical URL forms (YouTube, X, arXiv, tracking parameters, a trailing slash) and publication aliases, where they compared a raw post id or an exact stored URL before; `dupes-scan` may label pairs it did not label before. Stored ids in notes and tracker rows are unchanged.
- `intake_finalize` links a still-unlinked tracker row stored under another URL form of the same post when another row of the note is already linked; it never takes over a row linked to another note.
- `state.db` moves to schema v22 (stage outcomes and learned hosts). The step applies on the first start; no migration.

### Fixed

- An arXiv URL with a trailing slash (`/pdf/<id>/`) canonicalizes to the same `abs` form as the other arXiv forms.

## 1.5.0 — 2026-11-23

### Added

- Folder symlinks in the vault are followed: notes and files under a folder link are indexed, listed, watched and openable under their vault path, and stay indexed after a daemon restart. Edits under a link, new subdirectories, directories moved in or out, a dangling link whose target appears, and a link retargeted to another directory are picked up without a restart (D38).
- Startup logs aggregate counts of skipped folder links (loops, duplicate aliases of one directory, dangling links).

### Changed

- One vault path per directory: when two folder links (or a link and a real folder) reach the same directory, the real folder wins, else the first link in sorted path order; the others are skipped. A write or `bind_note` through a skipped path is refused (`REFUSED` 1005) instead of creating a second copy in the index.
- Automation never removes or moves files outside the vault root, whatever `CV_LINK_WRITE_ROOTS` allows. Steps count the skip in new outcome vars: tidy `orphans_outside`, file `move_skipped_outside`, reconcile_repair `dup_outside`, fanfic_title `fanfic_skipped_outside` (backfill: `outside`), localize `retire_skipped_outside`, dupes_resolve `trash_skipped_outside`, auto_file action `skipped_outside`.
- `index.db` moves to schema v3 (each row records its file's canonical location, so a link retargeted while the daemon was stopped is reindexed). The first start rebuilds the index; no migration.

### Fixed

- Security: a write, move or delete addressed through a folder link anywhere in the path is confined to the vault and `CV_LINK_WRITE_ROOTS`; before, only the final path component was checked, so a path through a folder link could act on files outside every write root. Attachment reuse goes through the same check, and trash storage reached through a link is refused.
- Editor: in a note that embeds the same image more than once, scrolling one copy out of view no longer turns a copy still on screen into a placeholder. Each copy now keeps the image loaded on its own.

## 1.4.0 — 2026-11-22

### Added

- Editor: PNM (`pgm`, `ppm`, `pbm`, `pnm`, `pam`), TGA, HDR, DDS, QOI, TIFF (`tif`, `tiff`), ICO and farbfeld (`ff`) files open in an image tab and render as image embeds in Reading (for example `![[shot.pgm]]`). The decoder takes the format from the file extension and falls back to sniffing the content, so TGA files, which carry no signature, decode too.
- Editor: Reading draws images inside table cells. An image scales to the cell width and honours a `|N` width, including Obsidian's escaped form `![[img.png\|200]]` inside a table; text and images in the same cell stack vertically, and the alt text is the copy text.

### Security

- Bump `url` 2.5.8 → 2.5.9 (and `form_urlencoded` 1.2.2 → 1.2.3) for RUSTSEC-2026-0592.

### Fixed

- Editor: a text selection in Reading is no longer cleared when another file in the vault is created, deleted or renamed (for example when intake files a new note or saves an attachment). The selection is kept whenever the note's displayed text is unchanged by the refresh.
- Editor: opening a binary file with an unrecognised extension (for example a `.pgm` screenshot) no longer hangs the editor by loading it into a text tab. A file whose first 8 KiB is not valid UTF-8 now goes to the system opener, as one containing a NUL byte already did. `exr`, `jxl`, `svg` and `avif` files still go to the system opener; the PNM, TGA, HDR, DDS, QOI, TIFF, ICO and farbfeld formats now open as images (see Added).

## 1.3.0 — 2026-11-21

### Added

- Enrich: the `intake_enrich` step key `delete_confidence` (0.0–1.0, default 0 = off). With it set, removed lines whose every claiming span has a confidence at or over the value are deleted and not folded; lines also claimed by `content_ends_after` or a banner, lines with a Keep label, lines in a code fence and lines an earlier fold group is anchored on still fold. Outcome vars `lines_deleted` and `spans_deleted`. It ships off and no migration sets it: in the validation run the model gave every span a confidence of 0.95 or higher, so its confidence cannot pick what is safe to delete (D37).
- `intake_enrich` `scope = "strip-top"` and the `intake-abstract-strip` action: remove the Abstract block from existing notes without a model call (counts `candidates`, `stripped`, `heading_restored`, `strip_conflict`).
- Editor: Reading draws a collapsed (`-`) callout as its title line; a click on the title of a `-` or `+` callout expands or collapses it. The state is per open document and resets when the note is reopened.
- Migration `0044`: updates the live `Intake Enrich.md` prompt, removes `intake-enrich-recover`, adds `intake-abstract-strip`, then runs the sources re-scan, the strip and the reconcile.

### Changed

- Enrich no longer writes the `[!abstract]` block at the top of a note, and the prompt no longer asks for a summary, entities or key claims. Any enrich write removes an existing block. The `top_block` outcome var is gone.
- Enrich misses: a long note is a miss only when the reply asked for anchors and none resolved or matched the note's existing fold. A long note with nothing to change is stamped `enriched`.
- Boilerplate learning and removal labels match lines by a date-masked key (digits and English month and weekday names are masked), so a header that carries the issue date is learned and removed like other recurring lines, and a Delete or Keep on one dated line applies to the same line with another date. A Keep wins over a Delete on the same key. `state.db` moves to schema v21, which clears the learned line sets; the next reconcile rebuilds them. Labels are kept.
- A YouTube clip keeps its `## Transcript` heading because of its source URL, no longer because the Abstract block's Contents list linked it.
- Removals review: a `[!removed]` fold is drawn collapsed with its title, line count and "Delete all"; the Delete / Keep rows show once it is expanded.

### Removed

- Enrich recovery: `scope = "recover"` is refused and the `intake-enrich-recover` action is removed from the example config (migration `0044` removes it from the live config).

### Known limits

- A click on a foldable callout title toggles it and does not start a text selection.
- A callout's expanded or collapsed state is tracked by position, so an edit that adds or removes a callout can move the state to a neighbouring callout.

## 1.2.1 — 2026-11-17

### Changed

- Publications: when several `sources.toml` records match a note or clip, every site (source proposal, clip filing, the frontmatter backfill and the reconcile) now picks the same one: a URL prefix first, then a host, then an author, the first record in the file winning each step. Alias hosts such as `youtu.be` or `twitter.com` now match a record listing `youtube.com` or `x.com` everywhere. The reconcile fills a blank `publication` from `sources.toml` before the tracker row, and now also matches by host. Existing `publication` values are not rewritten.
- Enrich recovery: the `intake_enrich` step now spells recovery `scope = "recover"`. A `recover = true` step key or a `recover` job param is refused with a message pointing at `scope = "recover"`. Migration `0043` rewrites the shipped `intake-enrich-recover` action to the new spelling.
- Daemon requests: `propose_source` now takes the note id (`{ id }`) and `next_fold_note` takes `{ after }`, the id of the note to continue from (a gone or unknown id starts from the first note). The editor and the daemon ship together; another client of these two requests must send ids.

### Fixed

- Transcript repair: a clip that had been enriched as a duplicate before the reconcile linked it as a transcript kept its chapter headings, so the transcript section ended at the first one and the refine skipped it as short. The repair now removes the old abstract and chapter headings and files the clip under the transcript kind, which runs the refine and a new enrich.
- Removals review: Delete, Keep and the trim commands in a tab whose note is gone now act on that document. Before, when a live note had the same path, the request could go to the live note.
- Enrich: every path that clears a note's `enriched` stamp now also clears `enrich-model` and `enrich-miss`. A leftover `enrich-miss` count could hold a restructured note back from the backfill.

## 1.2.0 — 2026-11-17

### Added

- `cv sources rescan [--dry-run]`: re-runs the publication phase of the reconcile on demand and prints its counts. A prefix match in `sources.toml` now decides a note's `publication` and replaces a different value (`publication_overwritten`).
- `cv removals export`: prints the removal labels as JSON lines. `state.db` moves to schema v20 (`removal_labels`).
- Removals review: the daemon requests `resolve_removals` (Delete or Keep a fold group, all groups, or trim a line range) and `next_fold_note`; fold groups carry kind and position metadata (`%% cv-fold … %%`), and Keep restores a group where it was. Deleting a group queues a media cleanup job (`removals-media-cleanup`).
- Editor: Reading shows Delete / Keep per fold group and Delete all on the removed callout; palette commands `next_note_with_removals` and `trim_selection.sponsor` / `.cta` / `.chrome` / `.footer` (no default key).
- Learning per publication: Keep labels veto, Delete labels strip in anchored runs, and RSS recurrence (3 posts and 30 % of the record's learned items) folds recurring head and tail lines as `chrome` / `footer` groups; mail keeps stripping on recurrence.
- Transcript linking: a clip of a link-only post becomes its transcript (`transcript-of` on the clip, `transcript` on the post); the reconcile repairs existing pairs (`transcript_linked`).
- `intake-enrich-recover` action and the `recover` key of the `intake_enrich` backfill step; migration `0042` adds the action, re-scans sources, reconciles, and runs the recovery and the backfill.

### Changed

- Reconcile: `publication_overwritten`, the `bp_*` learning counts and `transcript_linked` / `transcript_conflict` join the printed counts; a `sources.toml` change during a running re-match enqueues one follow-up run.
- Enrich: a long note whose enrich finds nothing counts `enrich-miss` and the backfill stops retrying it at 3.
- Editor: the fold controls are one row list above the fold's lines, only on the first top-level fold; trimming in Reading narrows by text match and can widen to more lines of the block. RSS fold writes do not recompute `description`.

### Fixed

- Superseding a stub with a fuller body no longer keeps the stub's `enriched` stamp, so the new body is enriched.

## 1.1.4 — 2026-11-17

### Fixed

- Editor: a gone note also leaves the gone state when its file comes back through an event the daemon could not attach a note id to, and when Keep finds the path already taken by the restored file (it stays gone until the restore lands, then keeps its edits behind the changed-on-disk bar). When an already-open note is moved onto a gone note's path, a clean gone note's tabs switch to it; a gone note with unsaved edits stays gone, and Keep refuses with a status message instead of overwriting the other note.

## 1.1.3 — 2026-11-17

### Fixed

- Editor: the struck-through tab title of a note whose file is gone draws its strikethrough through the text, not above it.
- Editor: a note whose file is restored on disk after it went gone (a new file at its path, also while the daemon was down) leaves the gone state — a clean note shows the restored file; a note with unsaved edits keeps them behind the changed-on-disk bar (Keep mine / Take theirs).
- Editor: in Reading mode the gone pill lines up with the body column instead of spanning the pane.

## 1.1.2 — 2026-11-17

### Fixed

- Settings: the `nav_links` help text names the Publications page under the configured `app_folder` instead of a fixed `_crucible/Publications.md`.
- Editor: a note whose file is gone from disk (deleted or moved out of the vault), clean or edited, now shows a full-width error pill in Source, Reading and Split with Keep (recreate the file) and Close (discard and close its tabs), and its tab title turns red and struck through; the old status-line message and the Source-only bar are gone, and a clean gone note no longer counts as an unsaved loss at quit.

## 1.1.1 — 2026-11-16

### Fixed

- Daemon: the idle and sampler memory releases now trim above 6 MiB of free-resident memory instead of 16 MiB, so a post-burst thread-arena residue of 7–16 MiB is no longer held for good.

## 1.1.0 — 2026-11-14

### Added

- **Publication records:** `sources.toml` now holds one `[[publication]]` per publication (its feeds, mail senders and list ids, hosts, URL prefixes, YouTube channel, kind and In Works) instead of separate blog, newsletter, serial and YouTube rows. The old tables still load, folded by publication name, and are deprecated; `cv sources migrate [--dry-run]` rewrites them as records. A sender, feed, host, prefix or channel shared by two records is a config error.
- **Sources overview:** Settings, Sources lists the publications grouped by kind, with an In Works toggle on each.
- **Create Source from note:** an editor command proposes a publication from the open note (name, kind, host and prefix, and the sender from the retained email) as an unsaved record in Settings, Sources, or opens the record that already matches.
- **`intake-frontmatter-backfill`:** a one-shot action that sets `read: false` on every older intake note that lacks it, and `publication` where blank, without overwriting anything. On the owner's vault the Reading List and Unread grow by roughly 600 notes.
- **Migration 0041:** reconciles intake first (so mail keyed by an old newsletter name is re-keyed), rewrites `sources.toml` as publication records, sets `[kinds.fanfic] works = true` and drops each record's own `works` that equals its kind default, then runs the backfill. It fails, touching nothing, when `sources.toml` does not load (for example a matcher shared by two publications). `cv sources migrate` warns when legacy newsletter names are about to be renamed.

### Changed

- **One note per post across a publication's hosts:** a post is identified by its publication and path, so the feed copy, the custom-domain copy and the email of one post are one note in either arrival order, and a new RSS post is resolved against the vault before it is written.
- **In Works per publication and per kind:** a publication is in Works when its own `works` says so, else when its kind's `works` in `kinds.toml` does, else not; Works rows and `file.serial` follow it, so Works Unread no longer lists a publication that is out of Works.
- **Saving sources re-matches unknown-sender rows:** a change to `sources.toml` enqueues a sources-only reconcile, so mail from a sender you just added is filed against it without a manual `cv intake reconcile`.

### Known limitations

- A `sources.toml` save that lands while a re-match is already running is folded into that run and may not be picked up until the next save or a full `cv intake reconcile`.

## 1.0.4 — 2026-11-13

### Changed

- **Home on list lines cycles:** in Source, a further Home at column 0 of a list or task line returns to the content start after the marker, so repeated Home presses cycle content start → indent end → column 0 → content start.
- **Ctrl+A selects the body first:** in a note with frontmatter, Ctrl+A in Reading or Source selects the body; pressing it again selects the whole note, properties included, and a third press returns to the body.
- **Reading typography:** Reading shows `->` `-->` `--` `---` `...` `!=` `>=` `<=` in prose as `→` `⟶` `–` `—` `…` `≠` `≥` `≤`. Inline code, code and math blocks, tags, URLs and `$math$` keep their ASCII. The file, Source mode, copy and search still use the ASCII: copying pastes ASCII, and find `->` highlights the arrow.

## 1.0.3 — 2026-11-13

### Changed

- **Fanfic `Ch` titles:** a clip titled `Fanfic <Story> Ch <n>, <Fandom>` (or `Ch. <n>`) is renamed to `<Story> - Chapter <n>` at filing, and by the `fanfic-title-backfill` action.
- **Home on list lines:** in Source, Home on a list or task line (`- `, `- [ ] `, `1. `, `1) [x] `) first stops just after the marker, then at the indent end and column 0 as before.
- **Reading uses Inter for body text:** plain Reading text was drawn in the generic sans-serif fallback (DejaVu Sans on Debian) instead of the app font, so Inter's arrows never showed; `<-` and `=>` now render as arrows in Reading as they do in Source. Stored, copied and found text is unchanged (`->` and `--` have no Inter substitution).
- **Image descriptions as alt text:** hovering a described vault image in Reading shows its stored description, and the image menu gains **Copy alt text** (the description, else the markdown alt). The daemon answers a new `image_description` request; an older daemon simply yields no description.
- **Selectable labels:** frontmatter property keys in Reading, and view titles, the filter chip and column headers, can be drag-selected and copied with Ctrl+C; a plain click on a column header still sorts. A Reading selection across a property row copies `key: value` once, and a boolean property now contributes its key line to a whole-note copy.

## 1.0.2 — 2026-11-11

### Changed

- **Hidden tabs release their images:** a tab that no pane shows no longer keeps its images, image-tab bitmap or PDF pages in memory; they are decoded again when the tab is shown. With 15 image-heavy notes open the editor settles about 240 MiB lower (measured against 1.0.1).
- **Image decodes are capped at two at a time:** opening image-heavy notes no longer decodes every image at once, which bounds the memory held by decodes in flight.
- **Search index open:** the first search opens the index on a blocking thread instead of a tokio worker, and `semsearch` 0.3.1 computes its sign codes straight from the stored vectors, so opening allocates about 45 MiB instead of about 428 MiB. Search results are unchanged.
- **View property decode:** view property values are decoded straight from the stored JSON text instead of through an intermediate JSON tree, which saves about 18 MiB of allocation per pass over the views. View results are unchanged.

## 1.0.1 — 2026-11-11

### Changed

- **Editor stays responsive while the daemon is busy:** opening, reloading and reconnecting a note settle off the UI thread, and an open note is addressed by its note id, so it follows a rename, a move, or a replacement by another note.
- **Reconnect states:** a note deleted while the editor was disconnected reads "file deleted on disk"; two rapid opens of the same unopened path keep the later one.
- **Config vocabulary:** an unknown `folder("<key>")` in a view definition is reported as one load notice, and the default Publications page follows `[structure] app_folder`; creating it from the explorer gives an empty note, the navigation link seeds it.
- **Memory:** both processes release freed heap through one `cv-malloc` entry (triggers and thresholds unchanged), and the protocol client no longer copies a reply's payload or keeps a large reply's line buffer.
- **View test goldens** are one line per column and per row.
- **Memory, replies:** the daemon serialises each reply straight to text (lower peak memory, no leftover allocator arenas), and its idle and 5-minute releases now trim above 16 MiB of free memory.
- **Memory, idle release:** the daemon releases freed heap once no request and no job has run for 20 seconds, so memory left by editor view requests no longer waits for the next job; the 5-minute tick stays as a backstop.
- **Memory, views:** a view run loads only the note properties its expressions can reach, and falls back to loading all of them when that set cannot be enumerated.
- **Reply key order:** object keys in a reply follow struct declaration order instead of sorted order (equal as JSON; clients that decode by field name are unaffected).

### Security

- **Dependency updates for three advisories:** `rusqlite` 0.40.2 → 0.41.1 with `libsqlite3-sys` 0.38.2 → 0.39.1 (RUSTSEC-2026-0459, through `semsearch` 0.3.0), `rustls-webpki` 0.103.15 → 0.103.16 and `webpki-root-certs` 1.0.9 → 1.0.12 (RUSTSEC-2026-0382, RUSTSEC-2026-0383).

### Added

- **Migration libs for new migrations:** `deploy/migrations/lib/view-def.sh` (anchored view-definition edits) and `anchor_array_add` (TOML array adds).

## 1.0.0 — 2026-11-08

First public release: a Rust Obsidian-Flavored-Markdown vault app that pairs a headless core daemon with an editor GUI client.

### Added

- **Headless daemon (`cv`):** the vault index, the only writer to the vault, an action runner, a durable job queue, and `obsidian://` URI intake.
- **Editor GUI client:** a lightweight native editor that talks to the daemon over a local protocol and never writes the vault itself.
- **Obsidian-Flavored Markdown:** parsing and editing of OFM notes (wikilinks, embeds, callouts, properties, tags).
- **Views:** Bases-style table and list views defined in TOML, with an expression language, filters, sorting and grouping.
- **Semantic and full-text search:** in-process semantic search plus an FTS5 index, available from the editor.
- **Config-driven vault structure:** the app folder, exclude list, raw-transcript folder, periodic-note folders, editor navigation and note property types are all configurable, with neutral defaults and examples under `config/examples/`.
- **Data-migration mechanism:** ordered, idempotent, append-only deploy migrations applied by the installer, for changes to a vault's live configuration beyond rebuild and restart.

### Changed

- **state.db baseline:** the schema history is folded into a single 1.0.0 baseline at `user_version` 17 (job telemetry and path lineage included). Databases at v17 open unchanged; versions 1 to 16 are refused with a message naming the baseline. From here, structural changes within a major version are appended migration steps, and the next major folds them into a new baseline. `index.db` and `search.db` remain derived and are rebuilt on a schema mismatch.
