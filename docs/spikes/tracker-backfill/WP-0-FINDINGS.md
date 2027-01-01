# Backfill of older posts: what is missing, and can it be read?

Measured on 2027-01-01 (indicative, one run). Vault and `state.db` were read on du-host-d without writing, totals only; the feeds and public pages were read from host-b. The scripts were throwaway.

## What the hub has

Method: every `tracker_items` row of kind `blog` with an address of one of the three sites, joined to the vault notes whose `source` or `post-id` is that address. "Text" is a note with at least 100 words below the frontmatter, "stub" one with fewer.

| Feed | Rows | Text | Stub | No note |
|---|---|---|---|---|
| Austin Vernon | 78 | 4 | 0 | 74 |
| Vicki Boykis | 21 | 8 | 12 | 1 |
| Dylan Castillo | 20 | 1 | 19 | 0 |

- All rows but one have the outcome `skipped`: status `-` for the 75 without a note (the cutoff seed of 2026-12-22), no status for the others. The one exception is a `line` of Austin Vernon, ticked, with a full note.
- The 31 stubs are in dated day folders. Their body is a heading and a few words. All have `post-id`, `source`, `published`, `word-count`, `has-body` and `read`; none has `complete`.
- Four posts of Vicki Boykis also have an old note in `_blog_metadata/`; each of them has a second note with the text.
- The feeds list 78, 20 and 20 posts, every one of them recorded, so one recorded post of Vicki Boykis is no longer listed.

## What can be read

Method: every post of the first two feeds was fetched once, at most 2 at a time; words counted between `<main>` and `</main>` without `<nav>`, scripts and styles, tags removed (not through `cv_ingest`). Images asked for with HEAD.

| Feed | Posts | Without a date | Page not 200 | Not exactly one `<main>` | Words min / median / max | Images | Size |
|---|---|---|---|---|---|---|---|
| Austin Vernon | 78 | 0 | 0 | 0 | 201 / 2,866 / 8,328 | 170 | 34.9 MB |
| Vicki Boykis | 20 | 0 | 0 | 0 | 191 / 743 / 13,436 | 114 | 16.8 MB |
| Dylan Castillo (text from the feed) | 20 | 0 | not fetched | not fetched | 104 / 1,138 / 22,923 | 36 | 5.4 MB |

The sizes cover every listed post, including those that already have their text, so they are an upper bound; two images gave no size. The vault has 2.0 GB and its git history 4.0 GB.
