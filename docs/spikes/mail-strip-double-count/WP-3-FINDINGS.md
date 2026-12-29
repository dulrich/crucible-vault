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
