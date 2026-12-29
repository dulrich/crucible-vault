# Baseline before the restore: verifier run of 2026-12-28

Indicative, counts only. `verify.py` (its header says what each key means) on the hub at 2026-12-28 19:33, before the install of 1.14.0, over the live `state.db`, the notes and the saved mails:

    ssh <hub> 'python3 -I - --vault <vault>' < docs/spikes/mail-strip-double-count/verify.py

"Long" is 12 whitespace-separated words everywhere. Two runs four seconds apart gave the same counts.

| | both ways | mail only |
|---|---|---|
| notes | 29 | 17 |
| notes with missing long paragraphs | 10 | 10 |
| missing paragraphs (words) | 105 (3,077) | 25 (816) |
| of them under a Delete label of the note / of the note or its publication | 0 / 0 | 15 / 15 |
| **notes left with an unconfirmed loss** | **10** | **6** |
| unconfirmed paragraphs (words) | 105 (3,077) | 10 (465) |
| unconfirmed: before the first surviving paragraph / after the last / between | 98 / 6 / 1 | 4 / 5 / 1 |

| the clean-up would still strip | notes | lines | long lines in no other mail, no Delete label | notes held back by the half-body guard |
|---|---|---|---|---|
| rule before 1.14.0 | 15 | 176 | 88 | 13 |
| rule of 1.14.0 | 16 | 99 | 0 | 0 |

## Reading it

- **The port agrees with the daemon.** The old rule gives 15 notes and 176 lines, the same as the daemon's own dry run of that day (`bp_stripped=15 bp_lines_stripped=176`).
- **The limit for the restore's dry run is 16 notes** (10 + 6). If it would change more, stop and find out why.
- **After the restore**, the 105 paragraphs of the both-ways notes should drop to 1 (the one between surviving paragraphs) plus those the restore reports as skipped; the 15 labelled ones stay missing.
- **Differences from `WP-0-FINDINGS.md`** (107 and 30 paragraphs, 23 mail-only notes): that count took in 6 notes of unknown senders, whose mail is never stripped, and counted words after dropping punctuation instead of as written. The notes with an unconfirmed loss are the same number in both.

# The restore: 2026-12-29

Indicative, counts only. 1.14.0 on both hosts, same vault commit, no verdicts waiting. Every live step was first run on a scratch copy of the vault, `state.db` and the saved mails on the hub (a second daemon without network, everything outside the copy read-only).

| | first dry run (08:56) | real run (about 09:07) |
|---|---|---|
| notes restored / lines | 9 / 57 | 13 / 191 |
| notes skipped as strips-again | 4 | 0 |
| lines left out: deleted / in a fold / no text | 6 / 23 / 29 | 6 / 23 / 29 |

| verifier | before | after |
|---|---|---|
| both ways: notes / long paragraphs missing | 10 / 105 | 1 / 1 (between surviving paragraphs) |
| mail only: unconfirmed notes / paragraphs | 6 / 10 | 3 / 4 (3 after, 1 between) |
| mail only: paragraphs under a Delete label, still out | 15 | 15 |
| the rule of 1.14.0 would strip: notes / lines / long lines found only there | 16 / 99 / 0 | 15 / 98 / 0 |

- **Why the counts changed between the runs.** The 4 skipped notes are of one publication. Some of its opening lines were in 8 of 26 learned items, 30.8 %, over the feed rule's 30 % (`RSS_MIN_PERCENT`), so the next reconcile would have folded the first 7 restored lines and then stripped 1 single-word line. One such line makes the restore skip the note. A new post at about 09:00 made it 8 of 27, 29.6 %. The run guarded on the first counts stopped, and the trial was repeated on a new copy before the real run.
- **What the restore changed besides the added lines:** 13 `word-count` values and 1 generated `description`. A second run restores 0 notes.
- **Reconcile after the restore, on the copy:** all 13 notes unchanged, 5 second copies merged. The guarded dry run on the live vault gives the same counts (`bp_stripped=15 bp_lines_stripped=98 bp_rss_folded=5 dup_merged=5`).
- **Not looked into:** why the 3 mail-only paragraphs after the last surviving one stay out.

# The first guarded reconcile: 2026-12-29 09:14

The schedule went back on at 09:14 and the missed 05:00 run started at once.

- **Counts:** `dup_merged=5 bp_stripped=20 bp_lines_stripped=104 bp_rss_folded=10 bp_lines_folded=54`; the dry run a few minutes earlier had 15, 98, 5 and 17.
- **4 of the 13 restored notes changed**, the 4 the first dry run had skipped. Their opening lines count as recurring again (28 learned items), so they were folded and 1 single-word line per note was stripped. Compared line by line, nothing else of the 4 notes is gone; no long line is.
- **Verifier after it:** both ways 1 paragraph missing, as before; mail only 3 unconfirmed paragraphs in 2 notes, as in the trial; the rule would strip 0 lines (`strip_new_notes=0`).
- **Images:** 11 moved to another folder with the merges, none lost; every reference from a live note resolves.
