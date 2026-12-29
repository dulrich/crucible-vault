"""Verifier of the mail strip and of `cv intake restore-stripped` (plan mail-strip-double-count, WP-3).

Read-only: opens `state.db` with mode=ro, reads the notes and the saved mails, writes nothing. The
output is `key=value` counts; it never carries note text, a title, a path or a sender.

Run it on the hub, from any host:

    ssh <hub> 'python3 -I - --vault <vault>' < docs/spikes/mail-strip-double-count/verify.py

What it reports, over the `via: email` notes of known senders whose mail is still saved:

- missing_*: long paragraphs of the note's own mail that are in no other saved mail of the sender and
  not in the note (its `[!removed]` fold counts as in the note). `both` = the post was learned from
  the feed and from the mail, `mail` = from the mail only. `labelled` = a Delete label of the note or
  of its publication covers the paragraph; `unconfirmed` = no label does. Unconfirmed paragraphs are
  split by where they stood: before the first surviving long paragraph, after the last, or between.
- strip_old_* / strip_new_*: what the clean-up would still take from the notes as they are, by the
  rule before 1.14.0 and by the rule of 1.14.0, labels included. `long_only_here` = long lines among
  them that are in no other saved mail of the sender, without a Delete label.

One definition of "long" everywhere: 12 or more whitespace-separated words of the line or paragraph
as written (`LONG_WORDS` in `crates/cv-ingest/src/boilerplate.rs`).

Limits: a Python port of `cv_ingest::boilerplate::plan`; the HTML is split into paragraphs by a small
parser, not by the daemon's renderer; everything from the enrichment fold on is left out of the strip
walk, other generated blocks are not recognized. A mail the daemon has not learned yet counts as
learned once.
"""

import argparse
import collections
import email
import email.policy
import glob
import html.parser
import os
import re
import sqlite3
import tomllib

LONG_WORDS = 12
MAX_GAP = 2
DATE_WORDS = set(
    "january february march april may june july august september october november december "
    "jan feb mar apr jun jul aug sep sept oct nov dec "
    "monday tuesday wednesday thursday friday saturday sunday mon tue wed thu fri sat sun".split()
)
BLOCK_TAGS = set(
    "p div td tr table li h1 h2 h3 h4 h5 h6 blockquote br ul ol section pre figure hr".split()
)
# The invisible preheader padding `cv_ingest::mail_clean` removes; it would count as words.
PADDING = re.compile("[\u034f\u00ad\u200b-\u200d\u2060\ufeff\u00a0]")
HIDDEN_TAGS = {"style", "script", "head", "title"}


def is_long(text):
    return len(text.split()) >= LONG_WORDS


def words(text):
    """Lower-case letters and digits only, link destinations left out: how texts are compared."""
    return " ".join(re.findall(r"[a-z0-9]+", re.sub(r"\]\([^)]*\)", " ", text).lower()))


def line_key(line):
    """`masked_key(normalize_line(line))` as the signed 64-bit integer SQLite holds."""
    norm = " ".join(line.split())
    if len(norm) <= 3:
        return None

    def mask(m):
        w = m.group(0)
        if w.isascii() and w.lower() in DATE_WORDS:
            return "\x02"
        return re.sub("[0-9]+", "\x01", w)

    h = 0xCBF29CE484222325
    for b in re.sub(r"\w+", mask, norm).encode():
        h = ((h ^ b) * 0x100000001B3) & (2**64 - 1)
    return h - 2**64 if h >= 2**63 else h


class Paragraphs(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.out = [""]
        self.hidden = 0

    def handle_starttag(self, tag, attrs):
        if tag in HIDDEN_TAGS:
            self.hidden += 1
        if tag in BLOCK_TAGS:
            self.out.append("")

    def handle_endtag(self, tag):
        if tag in HIDDEN_TAGS:
            self.hidden = max(0, self.hidden - 1)
        if tag in BLOCK_TAGS:
            self.out.append("")

    def handle_data(self, data):
        if not self.hidden:
            self.out[-1] += data


def read_mails(maildir):
    """Message-ID -> paragraphs as written."""
    mails = {}
    for path in glob.glob(maildir + "/**/*.eml", recursive=True):
        with open(path, "rb") as f:
            msg = email.message_from_binary_file(f, policy=email.policy.default)
        part = msg.get_body(("html", "plain"))
        if part is None:
            continue
        if part.get_content_type() == "text/html":
            p = Paragraphs()
            p.feed(part.get_content())
            p.close()
            paras = p.out
        else:
            paras = part.get_content().splitlines()
        mid = (msg["message-id"] or "").strip("<> \t")
        mails[mid] = [x for x in (PADDING.sub(" ", p) for p in paras) if words(x)]
    return mails


def split_note(path):
    with open(path, encoding="utf8") as f:
        text = f.read()
    m = re.match(r"---\n(.*?)\n---\n", text, re.S)
    return (m.group(1), text[m.end():]) if m else ("", text)


def without_fold(body):
    """The body's lines before the enrichment fold."""
    lines = body.split("\n")
    for i, l in enumerate(lines):
        if l.strip().startswith("%% cv-enrich") or "[!removed]" in l:
            return lines[:i]
    return lines


def fenced(lines):
    out, open_mark = [], None
    for l in lines:
        mark = next((f for f in ("```", "~~~") if l.lstrip().startswith(f)), None)
        out.append(open_mark is not None or mark is not None)
        if mark is not None:
            if open_mark is None:
                open_mark = mark
            elif open_mark == mark:
                open_mark = None
    return out


def stripped(lines, count, keep, delete, threshold, wall):
    """Indices of the non-blank lines the rule takes; the second value is the half-body guard."""
    kinds = []
    for l, f in zip(lines, fenced(lines)):
        content = "wall" if wall and is_long(l) else "content"
        k = line_key(l)
        if f:
            kinds.append(content)
        elif k is None:
            kinds.append("neutral")
        elif k in keep:
            kinds.append("kept")
        elif k in delete or count(k) >= threshold:
            kinds.append("boiler")
        else:
            kinds.append(content)

    def run(order):
        end = gap = 0
        for pos, i in enumerate(order):
            if kinds[i] == "boiler":
                end, gap = pos + 1, 0
            elif kinds[i] == "wall":
                break
            elif kinds[i] != "neutral":
                gap += 1
                if gap > MAX_GAP:
                    break
        return end

    n = len(lines)
    head, tail = run(range(n)), run(range(n - 1, -1, -1))
    gone = [
        i
        for i in range(n)
        if (i < head or i >= n - tail) and kinds[i] != "kept" and lines[i].strip()
    ]
    if len(gone) * 2 > sum(1 for l in lines if l.strip()):
        return [], True
    return gone, False


def main():
    ap = argparse.ArgumentParser(description="Counts of the mail strip's losses; read-only.")
    ap.add_argument("--vault", default=os.environ.get("CV_VAULT"), help="default: $CV_VAULT")
    ap.add_argument(
        "--state-db",
        default=os.environ.get("CV_STATE_DB", "~/.local/state/crucible-vault/state.db"),
        help="default: $CV_STATE_DB, else ~/.local/state/crucible-vault/state.db",
    )
    args = ap.parse_args()
    if not args.vault:
        ap.error("--vault or CV_VAULT is needed")
    vault = os.path.expanduser(args.vault)
    db = sqlite3.connect(f"file:{os.path.expanduser(args.state_db)}?mode=ro", uri=True)
    with open(os.path.join(vault, "_custom/crucible-vault/pipelines.toml"), "rb") as f:
        maildir = os.path.expanduser(tomllib.load(f)["mail"]["maildir"])
    mails = read_mails(maildir)

    counts, seen = collections.defaultdict(dict), collections.defaultdict(set)
    for s, k, c in db.execute("select source_key, line_key, count from mail_boilerplate"):
        counts[s][k] = c
    for s, m in db.execute("select source_key, message_id from mail_boilerplate_seen"):
        seen[s].add(m.strip("<>"))
    note_id = {
        p: i for i, p in db.execute("select id, path from note_ids where retired_ms is null")
    }
    keep, delete = collections.defaultdict(set), collections.defaultdict(set)
    said_note, said_pub = collections.defaultdict(list), collections.defaultdict(list)
    for n, pub, verdict, line in db.execute(
        "select note_id, publication, verdict, line from removal_labels"
    ):
        (delete if verdict == "delete" else keep)[pub].add(line_key(line))
        if verdict == "delete" and len(words(line).split()) >= 6:
            said_pub[pub].append(words(line))
            if n is not None:
                said_note[n].append(words(line))

    rows = [
        r
        for r in db.execute(
            "select source_kind, source_key, item_id, note_path from tracker_items "
            "where note_path is not null and source_kind in ('mail', 'blog')"
        )
        if os.path.isfile(os.path.join(vault, r[3]))
    ]
    posts = collections.defaultdict(list)
    notes = []
    for kind, s, item, path in rows:
        if kind == "blog":
            posts[path].append(item)
        elif s != "unknown-sender" and item.strip("<>") in mails:
            fm, body = split_note(os.path.join(vault, path))
            if re.search(r'^via:\s*"?email"?\s*$', fm, re.M | re.I):
                notes.append((s, item.strip("<>"), path, fm, body))
    text = {m: " ".join(words(x) for x in v) for m, v in mails.items()}
    by_sender = collections.defaultdict(set)
    for s, mid, *_ in notes:
        by_sender[s].add(mid)

    res = collections.OrderedDict()

    def add(key, n):
        res[key] = res.get(key, 0) + n

    for tag in ("both", "mail"):
        for k in ("notes", "missing_notes", "missing_paras", "missing_words",
                  "labelled_paras_note", "labelled_paras_any", "unconfirmed_notes",
                  "unconfirmed_paras", "unconfirmed_words", "unconfirmed_before",
                  "unconfirmed_after", "unconfirmed_between"):
            res[f"{tag}_{k}"] = 0
    for rule in ("old", "new"):
        for k in ("notes", "lines", "long_only_here", "guarded_notes"):
            res[f"strip_{rule}_{k}"] = 0

    for s, mid, path, fm, body in notes:
        feed = any(m.startswith("rss:") for m in seen[s])
        tag = "both" if any("rss:" + i in seen[s] for i in posts[path]) else "mail"
        pub = re.search(r'^publication:\s*["\']?(.*?)["\']?\s*$', fm, re.M)
        pub = pub.group(1) if pub else ""
        others = [text[o] for o in by_sender[s] if o != mid]
        add(f"{tag}_notes", 1)

        # Lost already. The first and last word are left out: links and joins differ there.
        have = words(body)
        core = lambda x: " ".join(words(x).split()[1:-1])
        paras = [x for x in mails[mid] if is_long(x) and core(x)]
        present = [i for i, x in enumerate(paras) if core(x) in have]
        covers = lambda x, said: any(l in words(x) or words(x) in l for l in said)
        missing = [
            i
            for i, x in enumerate(paras)
            if core(x) not in have and not any(core(x) in o for o in others)
        ]
        by_note = [i for i in missing if covers(paras[i], said_note[note_id.get(path)])]
        by_any = [i for i in missing if i in by_note or covers(paras[i], said_pub[pub])]
        open_ = [i for i in missing if i not in by_any]
        size = lambda ix: sum(len(paras[i].split()) for i in ix)
        add(f"{tag}_missing_notes", bool(missing))
        add(f"{tag}_missing_paras", len(missing))
        add(f"{tag}_missing_words", size(missing))
        add(f"{tag}_labelled_paras_note", len(by_note))
        add(f"{tag}_labelled_paras_any", len(by_any))
        add(f"{tag}_unconfirmed_notes", bool(open_))
        add(f"{tag}_unconfirmed_paras", len(open_))
        add(f"{tag}_unconfirmed_words", size(open_))
        if present:
            before = sum(i < present[0] for i in open_)
            after = sum(i > present[-1] for i in open_)
            add(f"{tag}_unconfirmed_before", before)
            add(f"{tag}_unconfirmed_after", after)
            add(f"{tag}_unconfirmed_between", len(open_) - before - after)

        # Still to come.
        own = 0 if mid in seen[s] else 1
        lines = without_fold(body)
        k_pub, d_pub = keep[pub], delete[pub]
        for rule, threshold, wall in (("old", 2, False), ("new", 3 if feed else 2, True)):
            gone, guarded = stripped(
                lines, lambda k: counts[s].get(k, 0) + own, k_pub, d_pub, threshold, wall
            )
            add(f"strip_{rule}_guarded_notes", guarded)
            add(f"strip_{rule}_notes", bool(gone))
            add(f"strip_{rule}_lines", len(gone))
            add(
                f"strip_{rule}_long_only_here",
                sum(
                    is_long(lines[i])
                    and line_key(lines[i]) not in d_pub
                    and not any(words(lines[i]) in o for o in others)
                    for i in gone
                ),
            )
    print(f"mails={len(mails)}")
    for k, v in res.items():
        print(f"{k}={int(v)}")


if __name__ == "__main__":
    main()
