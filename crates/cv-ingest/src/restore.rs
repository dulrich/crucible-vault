//! The pure half of `cv intake restore-stripped` (plan `mail-strip-double-count` WP-2): puts lines
//! the old mail strip rule took from the start and the end of a note's body back, from a rendering
//! of the saved message.
//!
//! **Comparing lines.** The rendering and the note do not spell a line the same: `localize` runs
//! after the strip and rewrites destinations, and a removal label holds the line as the fold had
//! it. So the body, the fold, the labels and the rendering are all compared by [`compare_key`]:
//! the line without link and image destinations, normalized and date-masked.
//!
//! **When unsure, nothing.** A body that does not line up with the rendering is left alone
//! ([`Restored::Misaligned`]). A line that is misplaced or restored by mistake is worse than one
//! that stays out.

use std::collections::HashSet;

use cv_text::blocks::{self, LineClass};

use crate::boilerplate::{mask, normalize_line};
use crate::enrich::fold_groups;

// ---- comparing lines ----------------------------------------------------------------------------

/// A line reduced to its text.
struct Reduced {
    /// The line without link and image destinations; a link keeps its text, an image nothing.
    text: String,
    /// The line holds an image, an attachment or an HTML media element.
    media: bool,
}

/// The key two spellings of one line share: link and image destinations removed, then
/// [`normalize_line`], then [`mask`]. A Markdown link keeps its text, a wikilink its alias or else
/// its target, an image nothing (`localize` empties the alt text). `None` when [`normalize_line`]
/// rejects what is left.
#[must_use]
pub fn compare_key(line: &str) -> Option<String> {
    key_of(&reduce(line).text)
}

fn key_of(text: &str) -> Option<String> {
    normalize_line(text).map(|n| mask(&n))
}

/// HTML elements `localize` treats as media.
const MEDIA_TAGS: [&str; 9] = [
    "img", "picture", "source", "video", "audio", "iframe", "embed", "object", "svg",
];

/// Reduces one line. Its own small scanner: the one `localize` uses (`cv_text::md_refs`) is
/// private and finds only attachment refs, not reference links, autolinks or bare URLs.
fn reduce(line: &str) -> Reduced {
    let mut out = Reduced {
        text: String::with_capacity(line.len()),
        media: false,
    };
    if !is_link_definition(line) {
        reduce_into(line, &mut out);
    }
    out
}

/// A reference link's definition (`[id]: url`, not a footnote's `[^1]: text`).
fn is_link_definition(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('[')
        && !t.starts_with("[^")
        && bracket_end(t, 0).is_some_and(|e| t[e..].starts_with(':'))
}

fn reduce_into(s: &str, out: &mut Reduced) {
    let mut i = 0;
    while let Some(c) = s[i..].chars().next() {
        let rest = &s[i..];
        let used = match c {
            '\\' => {
                let n = 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
                out.text.push_str(&rest[..n]);
                Some(n)
            }
            '!' => image_len(rest).inspect(|_| out.media = true),
            '[' => link(rest, out),
            '<' => angle(rest, out),
            _ if s[..i]
                .chars()
                .next_back()
                .is_none_or(|p| !p.is_alphanumeric()) =>
            {
                url_len(rest)
            }
            _ => None,
        };
        match used {
            Some(n) => i += n,
            None => {
                out.text.push(c);
                i += c.len_utf8();
            }
        }
    }
}

/// Whether a link destination or wikilink target is a localized file (`…_MD5.<ext>`).
fn is_managed(dest: &str) -> bool {
    dest.contains("_MD5.")
}

/// The length of the image `s` starts with: `![[…]]`, `![…](…)` or `![…][…]`.
fn image_len(s: &str) -> Option<usize> {
    if let Some(inner) = s.strip_prefix("![[")
        && let Some(end) = inner.find("]]")
    {
        return Some(3 + end + 2);
    }
    let close = bracket_end(s, 1)?;
    paren_end(s, close).or_else(|| bracket_end(s, close))
}

/// The link `s` starts with: writes its text and returns its length.
fn link(s: &str, out: &mut Reduced) -> Option<usize> {
    if let Some(inner) = s.strip_prefix("[[")
        && let Some(end) = inner.find("]]")
        && !inner[..end].contains('[')
    {
        let (target, alias) = match inner[..end].split_once('|') {
            Some((t, a)) => (t, Some(a)),
            None => (&inner[..end], None),
        };
        out.media |= is_managed(target);
        out.text.push_str(alias.unwrap_or(target));
        return Some(2 + end + 2);
    }
    let close = bracket_end(s, 0)?;
    let end = paren_end(s, close).or_else(|| bracket_end(s, close))?;
    out.media |= is_managed(&s[close..end]);
    reduce_into(&s[1..close - 1], out);
    Some(end)
}

/// The autolink or HTML tag `s` starts with; another `<` is text.
fn angle(s: &str, out: &mut Reduced) -> Option<usize> {
    let end = s.find('>')?;
    let inner = &s[1..end];
    if !inner.contains(char::is_whitespace) && (inner.contains("://") || inner.contains('@')) {
        return Some(end + 1);
    }
    let name: String = inner
        .trim_start_matches('/')
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    if MEDIA_TAGS.contains(&name.as_str()) {
        out.media = true;
        return Some(end + 1);
    }
    (name == "a").then_some(end + 1)
}

/// The length of the bare URL `s` starts with; trailing punctuation and an unbalanced `)` are text.
fn url_len(s: &str) -> Option<usize> {
    let has = |p: &str| s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p));
    if !["http://", "https://", "www."].into_iter().any(has) {
        return None;
    }
    let mut url = &s[..s
        .find(|c: char| c.is_whitespace() || c == '<')
        .unwrap_or(s.len())];
    while let Some(last) = url.chars().next_back() {
        let text = match last {
            ')' => url.matches(')').count() > url.matches('(').count(),
            ']' => url.matches(']').count() > url.matches('[').count(),
            _ => ".,;:!?*_~'\"".contains(last),
        };
        if !text {
            break;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    Some(url.len())
}

/// The end (past the `]`) of the bracket pair opening at byte `at` of `s`; pairs nest.
fn bracket_end(s: &str, at: usize) -> Option<usize> {
    let b = s.as_bytes();
    if b.get(at) != Some(&b'[') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = at;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The end (past the `)`) of the destination opening at byte `at` of `s`: `<…>`, balanced and
/// escaped parentheses, and a quoted title that may hold a `)`. A destination that does not close
/// that way ends at its first unescaped `)`, as in `cv_text::md_refs`.
fn paren_end(s: &str, at: usize) -> Option<usize> {
    let b = s.as_bytes();
    if b.get(at) != Some(&b'(') {
        return None;
    }
    let mut i = at + 1;
    while b.get(i) == Some(&b' ') {
        i += 1;
    }
    if b.get(i) == Some(&b'<')
        && let Some(n) = s[i..].find('>')
    {
        i += n + 1;
    }
    let (mut depth, mut quote, mut first) = (0usize, None, None);
    while i < b.len() {
        let c = b[i];
        match (c, quote) {
            (b'\\', _) => i += 1,
            (_, Some(q)) => {
                if c == b')' {
                    first = first.or(Some(i + 1));
                }
                if c == q {
                    quote = None;
                }
            }
            (b'"' | b'\'', None) if matches!(b[i - 1], b' ' | b'\t') => quote = Some(c),
            (b'(', None) => depth += 1,
            (b')', None) if depth == 0 => return Some(i + 1),
            (b')', None) => {
                first = first.or(Some(i + 1));
                depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    first
}

// ---- restoring ----------------------------------------------------------------------------------

/// Lines the old rule took that stay out, by reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LeftOut {
    /// A Delete label covers the line.
    pub deleted: usize,
    /// The note's `[!removed]` fold holds the line.
    pub folded: usize,
    /// The line holds an image or attachment, or no text without its destinations.
    pub no_text: usize,
}

/// What [`restore`] found for one note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restored {
    /// No line comes back.
    Nothing(LeftOut),
    /// Lines would come back, but the body does not line up with the rendering.
    Misaligned,
    /// The new body and the lines put back, in order.
    Body {
        body: String,
        lines: Vec<String>,
        left: LeftOut,
    },
}

/// What happens to one line of the rendering.
#[derive(Clone, Copy, PartialEq)]
enum Fate {
    /// Not taken by the old rule, blank, or still in the body.
    Skip,
    Deleted,
    Folded,
    NoText,
    Back,
}

/// Puts the lines of `rendered` (the mail as capture renders it, before the strip) that `lost`
/// marks back into `body` (a note without its frontmatter), when they stand before the first or
/// after the last line the body still has. `deleted` holds the [`compare_key`]s of the Delete
/// labels that cover the note. Every byte of `body` stays, in place and order.
#[must_use]
pub fn restore(
    body: &str,
    rendered: &[&str],
    lost: &[bool],
    deleted: &HashSet<String>,
) -> Restored {
    let raw: Vec<&str> = body.split('\n').collect();
    let classes = blocks::generated(&raw).classes;
    let source: Vec<Reduced> = rendered.iter().map(|l| reduce(l)).collect();
    let keys: Vec<Option<String>> = source.iter().map(|r| key_of(&r.text)).collect();
    let plain: Vec<Option<String>> = raw
        .iter()
        .zip(&classes)
        .filter(|(l, c)| !c.is_generated() && !l.trim().is_empty())
        .map(|(l, _)| compare_key(l))
        .collect();
    let in_body: HashSet<&String> = plain.iter().flatten().collect();
    let in_fold: HashSet<String> = fold_groups(body)
        .iter()
        .flat_map(|g| &g.lines)
        .filter_map(|l| compare_key(l))
        .collect();
    let fates: Vec<Fate> = (0..rendered.len())
        .map(|i| {
            if !lost.get(i).copied().unwrap_or(false) || rendered[i].trim().is_empty() {
                return Fate::Skip;
            }
            let text = &source[i].text;
            let Some(key) = keys[i]
                .as_ref()
                .filter(|_| !source[i].media && text.contains(char::is_alphanumeric))
            else {
                return Fate::NoText;
            };
            if in_body.contains(key) {
                Fate::Skip
            } else if in_fold.contains(key) {
                Fate::Folded
            } else if deleted.contains(key) {
                Fate::Deleted
            } else {
                Fate::Back
            }
        })
        .collect();
    let any_back = fates.contains(&Fate::Back);
    let ends = body_ends(&raw, &classes).zip(align(&plain, rendered, &keys));
    let Some(((first, last), (before, after))) = ends else {
        return if any_back {
            Restored::Misaligned
        } else {
            Restored::Nothing(LeftOut::default())
        };
    };
    let outer: Vec<usize> = (0..before).chain(after..rendered.len()).collect();
    let count = |f: Fate| outer.iter().filter(|&&i| fates[i] == f).count();
    let left = LeftOut {
        deleted: count(Fate::Deleted),
        folded: count(Fate::Folded),
        no_text: count(Fate::NoText),
    };
    let back = |r: std::ops::Range<usize>| -> Vec<usize> {
        r.filter(|&i| fates[i] == Fate::Back).collect()
    };
    let (head, tail) = (back(0..before), back(after..rendered.len()));
    if head.is_empty() && tail.is_empty() {
        return Restored::Nothing(left);
    }
    Restored::Body {
        body: splice(body, &raw, rendered, (first, &head), (last, &tail)),
        lines: head
            .iter()
            .chain(&tail)
            .map(|&i| rendered[i].to_owned())
            .collect(),
        left,
    }
}

/// The body's first and last non-blank line outside the generated blocks (the top block, the
/// fold). `None` when there is none, or when a block stands between them: then "before the fold"
/// and "after the last line" are not one place.
fn body_ends(raw: &[&str], classes: &[LineClass]) -> Option<(usize, usize)> {
    let own = |i: &usize| classes[*i] != LineClass::Block && !raw[*i].trim().is_empty();
    let first = (0..raw.len()).find(own)?;
    let last = (0..raw.len()).rev().find(own)?;
    (!classes[first..=last].contains(&LineClass::Block)).then_some((first, last))
}

/// Lines the body up with the rendering: `(before, after)`, where the rendering's lines
/// `..before` stand before everything the body still has and `after..` stand after it.
///
/// `plain` holds the key of each non-blank body line. The first and the last keyed one must be in
/// the rendering, and the body lines that are in it must stand there in the same order; the others
/// are the user's edits. A line that occurs more than once takes the place that restores less:
/// the earliest for the opening, the latest for the closing.
///
/// A body line without a key (an image) cannot be compared. The ones outside the first or last
/// keyed line are matched by place: the rendering must have at least as many such lines right
/// there, and nothing is put between them and the text.
fn align(
    plain: &[Option<String>],
    rendered: &[&str],
    keys: &[Option<String>],
) -> Option<(usize, usize)> {
    let known: HashSet<&String> = keys.iter().flatten().collect();
    let first = plain.iter().position(Option::is_some)?;
    let last = plain.iter().rposition(Option::is_some)?;
    let known_key = |i: usize| plain[i].as_ref().is_some_and(|k| known.contains(k));
    if !known_key(first) || !known_key(last) {
        return None;
    }
    let shared: Vec<&String> = plain
        .iter()
        .flatten()
        .filter(|k| known.contains(k))
        .collect();
    // Greedy from the start gives the first line its earliest place, and fails only when no
    // placement in order exists; the last line's latest place is then in order too.
    let mut at = 0;
    for k in &shared {
        at += keys[at..].iter().position(|x| x.as_ref() == Some(*k))? + 1;
    }
    let (head, tail) = (*shared.first()?, *shared.last()?);
    let start = keys.iter().position(|x| x.as_ref() == Some(head))?;
    let end = keys.iter().rposition(|x| x.as_ref() == Some(tail))?;
    let before = past_unkeyed((0..start).rev(), start, first, rendered, keys)?;
    let after = past_unkeyed(
        end + 1..keys.len(),
        end,
        plain.len() - 1 - last,
        rendered,
        keys,
    )?;
    Some((before, after + 1))
}

/// Walks `order` away from the anchor at `from` over `n` lines without a key (blank ones aside)
/// and returns where the last of them stands; `None` when a keyed line or the end comes first.
fn past_unkeyed(
    order: impl Iterator<Item = usize>,
    from: usize,
    n: usize,
    rendered: &[&str],
    keys: &[Option<String>],
) -> Option<usize> {
    let mut at = from;
    let mut left = n;
    for i in order.filter(|&i| !rendered[i].trim().is_empty()) {
        if left == 0 {
            break;
        }
        if keys[i].is_some() {
            return None;
        }
        at = i;
        left -= 1;
    }
    (left == 0).then_some(at)
}

/// `body` with the rendering's lines `head` put before its line `first` and `tail` after its line
/// `last`: one blank line at each seam, and one between two restored lines where the rendering has
/// one.
fn splice(
    body: &str,
    raw: &[&str],
    rendered: &[&str],
    (first, head): (usize, &[usize]),
    (last, tail): (usize, &[usize]),
) -> String {
    let nl = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let start_of = |i: usize| raw[..i].iter().map(|l| l.len() + 1).sum::<usize>();
    let block = |lines: &[usize]| {
        let mut out = String::new();
        for (n, &i) in lines.iter().enumerate() {
            if n > 0 {
                out.push_str(nl);
                if rendered[lines[n - 1]..i]
                    .iter()
                    .any(|l| l.trim().is_empty())
                {
                    out.push_str(nl);
                }
            }
            out.push_str(rendered[i]);
        }
        out
    };
    let text_before = |i: usize| i > 0 && !raw[i - 1].trim().is_empty();
    let text_after = |i: usize| raw.get(i + 1).is_some_and(|l| !l.trim().is_empty());
    let a = start_of(first);
    let b = start_of(last) + raw[last].trim_end_matches('\r').len();
    let mut out = body[..a].to_owned();
    if !head.is_empty() {
        if text_before(first) {
            out.push_str(nl);
        }
        out.push_str(&block(head));
        out.push_str(nl);
        out.push_str(nl);
    }
    out.push_str(&body[a..b]);
    if !tail.is_empty() {
        out.push_str(nl);
        out.push_str(nl);
        out.push_str(&block(tail));
        if text_after(last) {
            out.push_str(nl);
        }
    }
    out.push_str(&body[b..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_spellings_of_a_line_share_a_key_and_different_text_does_not() {
        for (remote, local) in [
            (
                "Read [the *long* report](https://a.example/x_(1).html \"A (b)\") on May 3",
                "Read [the *long* report](_files/x.html) on June 12",
            ),
            (
                r"See [it](https://a.example/p\(1\).html) here",
                "See [[notes/it|it]] here",
            ),
            ("See [the map][m1] here", "See [the map](<a b.html>) here"),
            (
                "Go to https://a.example/x_(y), then rest",
                "Go to <https://b.example>, then rest",
            ),
            (
                "Text ![alt](https://a.example/p.png) more",
                "Text ![[p_MD5.png]] more",
            ),
            (
                "[![alt](https://a.example/p.png)](https://a.example) Caption",
                "[![](p_MD5.png)](https://b.example) Caption",
            ),
        ] {
            assert!(compare_key(remote).is_some(), "{remote}");
            assert_eq!(compare_key(remote), compare_key(local), "{remote}");
        }
        assert_eq!(
            compare_key("See [[Some page]]"),
            compare_key("See Some page")
        );
        assert_ne!(
            compare_key("[the report](https://a.example)"),
            compare_key("[the review](https://a.example)")
        );
        for empty in [
            "![alt text](https://a.example/p.png)",
            "![[p_MD5.png]]",
            "[![alt](a.png)](https://a.example)",
            "https://a.example/a/long/path",
            "<https://a.example>",
            "[m1]: https://a.example \"Title\"",
            "",
        ] {
            assert_eq!(compare_key(empty), None, "{empty}");
        }
    }

    /// [`restore`] with every line of `rendered` lost.
    fn all(body: &str, rendered: &str) -> Restored {
        let lines: Vec<&str> = rendered.split('\n').collect();
        restore(body, &lines, &vec![true; lines.len()], &HashSet::new())
    }

    fn body_of(r: Restored) -> String {
        match r {
            Restored::Body { body, .. } => body,
            r => panic!("{r:?}"),
        }
    }

    const MAIL: &str = "Open one\nOpen two\n\nOpen three\n\nBody one\n\nBody two\n\nBody three\n\nEnd one\n\nEnd two\nEnd three";

    #[test]
    fn lines_come_back_in_order_with_their_blank_lines_and_no_byte_of_the_body_changes() {
        let core = "Body one\n\n\n%% mine %%\nBody two  \n\nBody three";
        for (lead, trail) in [
            ("\n", "\n"),
            ("", ""),
            (
                "%% cv-enrich %%\n> [!summary]\n> S\n\n%% /cv-enrich %%\n",
                "\n%% cv-enrich %%\n> [!removed]-\n> Gone\n\n%% /cv-enrich %%\n\n",
            ),
        ] {
            let got = body_of(all(&format!("{lead}{core}{trail}"), MAIL));
            let seam = if lead.len() > 1 { "\n" } else { "" };
            assert_eq!(
                got,
                format!(
                    "{lead}{seam}Open one\nOpen two\n\nOpen three\n\n{core}\n\nEnd one\n\nEnd two\nEnd three{seam}{trail}"
                )
            );
        }
        let got = body_of(all("\r\nBody one\r\n\r\nBody three\r\n", MAIL));
        assert!(!got.replace("\r\n", "").contains('\n'), "{got:?}");
        assert!(got.ends_with("Body three\r\n\r\nEnd one\r\n\r\nEnd two\r\nEnd three\r\n"));
    }

    #[test]
    fn a_body_that_does_not_line_up_is_left_alone() {
        for body in [
            "My own start\n\nBody two\n\nBody three",
            "Body one\n\nBody two\n\nMy own end",
            "Body two\n\nBody one\n\nBody three",
            "Body one\n\nBody three\n\nBody two\n\nBody three",
            // An image the mail does not have at that place.
            "![[mine_MD5.png]]\n\nBody one\n\nBody three",
            // Text of the user after the fold.
            "Body one\n%% cv-enrich %%\n> [!removed]-\n> Gone\n\n%% /cv-enrich %%\nBody three",
            "",
        ] {
            assert_eq!(all(body, MAIL), Restored::Misaligned, "{body}");
        }
    }

    #[test]
    fn a_repeated_anchor_takes_the_place_that_restores_less() {
        let mail = "Lost opening\n\nTitle\n\nLost middle\n\nTitle\n\nBody\n\nCheers\n\nLost inner\n\nCheers\n\nLost closing";
        assert_eq!(
            body_of(all("Title\n\nBody\n\nCheers", mail)),
            "Lost opening\n\nTitle\n\nBody\n\nCheers\n\nLost closing"
        );
    }

    #[test]
    fn a_kept_lead_image_keeps_its_place_and_lost_images_and_rules_are_only_counted() {
        let mail = "![a](https://a.example/logo.png)\n\nLost opening\n\n![b](https://a.example/lead.png)\n\nBody one\n\nBody two\n\n* * *\n\nLost closing";
        let r = all("![[lead_MD5.png]]\n\nBody one\n\nBody two", mail);
        let Restored::Body { body, lines, left } = r else {
            panic!("{r:?}");
        };
        assert_eq!(
            body,
            "Lost opening\n\n![[lead_MD5.png]]\n\nBody one\n\nBody two\n\nLost closing"
        );
        assert_eq!(lines, ["Lost opening", "Lost closing"]);
        assert_eq!((left.no_text, left.deleted, left.folded), (2, 0, 0));
    }
}
