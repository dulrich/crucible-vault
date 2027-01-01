# Teaser pages: is the one `<main>` element good enough?

Measured on 2027-01-01 on host-b (indicative, one sample per site). Only public blog pages were read, no vault notes.

Method (the scripts were throwaway):

- Sample: every 6th item of Austin Vernon's feed (12 of 78), the 12 newest of Vicki Boykis, and for the 20 newest posts of The Founders' Fuel the answer of `/api/v1/posts/<slug>`. One request a second.
- The text between `<main …>` and `</main>` went through `cv_ingest::html_to_markdown` and `cv_ingest::word_count` of 1.14.5. Tags were counted in the HTML, code fences, links and images in the Markdown.
- Second pass: `<nav>…</nav>` removed, `src` and `href` of images and links resolved against the post's address from the feed, converted again. Every 4th image, 25 in all, was asked for with HEAD.
- Hub counts: `cv state snapshot`, then `select access, complete, count(*) from tracker_items where source_kind='blog' group by 1,2`.

## Austin Vernon and Vicki Boykis: yes, with two corrections

12 pages each. Feeds: no item has a content element, only a teaser.

| | Austin Vernon | Vicki Boykis |
|---|---|---|
| exactly one `<main>` / any `<article>` | 12 of 12 / 0 | 12 of 12 / 0 |
| words in `<main>` | 966 to 8,328 | 199 to 14,091 |
| header, footer, aside, form, script, style in `<main>` | 0 | 0 |
| `<nav>` in `<main>` | 0 | 1 on each page (previous and next post, 6 to 14 words) |
| code blocks in the page / in the Markdown | 24 / 24 | 7 / 7 |
| images in `<main>`, of them with a relative address | 26, all | 100, all |

- **Relative addresses.** Every image and many links have one, and some attributes are unquoted. `html_to_markdown` leaves them as they are, so nothing could be saved locally. Made absolute against the post's address, 0 of 493 links and images stayed relative, and 25 of 25 sampled images answered 200.
- **`<nav>` has to go.** What then stays beside the article: the page's own title, the date line, and a line of tags at the end.
- **Host.** Austin Vernon's feed is on `www.austinvernon.site`, its items link to `austinvernon.site`, and the page redirects back to `www`. A host check has to ignore `www.`.
- **Smallest real post:** 199 words.

## Substack: nothing to fetch

- The Founders' Fuel, 20 newest posts: the feed has the whole text of all 5 free ones (feed 374 to 1,866 words, stated 363 to 1,816). The 15 incomplete ones are all `only_paid`.
- Hub, `tracker_items` of kind `blog`: 105 rows with `access = free`, all of them complete.

The draft's Substack part (take the text from the probe's answer) would have had no post to work on.

## Dylan Castillo: `body = "full"` is enough

20 items, each with the whole text in `<description>` (104 to 22,924 words); 36 images, none with a relative address.
