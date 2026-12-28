# Mail strip removes article text: measurements of 2026-12-28

Indicative, counts only. Run read-only on the hub over the live `state.db`, the notes and the saved `.eml` files, with a Python port of `cv_ingest::boilerplate::plan` (labels ignored). "Long" is 12 words or more; "in no other mail" is judged on the words of the other mails of the same sender, links left out. "Both ways" is a note whose post was learned from the feed and from the mail.

## Base

- 70 saved mails, 64 of them from known senders. 52 `via: email` notes with a saved mail: 29 both ways, 23 mail only. 13 publications have mails, 8 of those also have feed posts.
- One pair of mails of one sender shares over half of its long paragraphs (a resend). No note has more than one mail.

## Lost already (long paragraphs of the note's own mail, in no other mail, not in the note)

| | both ways | mail only |
|---|---|---|
| notes with a loss | 10 of 29 | 12 of 23 |
| paragraphs (words) | 107 (3,211) | 30 (943) |
| of them confirmed by the user with Delete on that note | 0 | 20 (469) |
| notes left with an unconfirmed loss | 10 | 6 |
| unconfirmed: before the first surviving paragraph / after the last / between | 99 / 7 / 1 | 4 / 5 / 1 |

The user's Delete verdicts of that day: 78 lines in 14 notes (13 mail only, 1 both ways), 4 publications, stored on both hosts. The one in a both-ways note explains none of the losses.

## Pending strip by rule

| rule | notes | lines | long lines in no other mail | of them gap lines |
|---|---|---|---|---|
| today: count 2, up to 2 gap lines of any length | 12 | 128 | 52 | 18 |
| count 3 when the publication has feed posts | 18 | 118 | 18 | 18 |
| the same, and a long gap line ends the run | 16 | 99 | 1 | 1 |
| recurrence counted over mails only | 21 | 158 | 24 | 24 |

No long gap line of any rule is in another mail, so ending the run at one keeps no recurring footer in this corpus. The half-body guard held 12 notes back under today's rule and none under the third.

The real dry run of the same day (after three `list_id` lines were added): `bp_stripped=15 bp_lines_stripped=176 dup_merged=5`.
