//! Three-way line merge (plan `multi-host-replica` WP-1). Pure.
//!
//! Lines are compared without their line ending, so a side that only changed CRLF or the final
//! newline does not conflict with a side that changed text; each written line keeps the ending of
//! the side that owns it. Changes that touch, with no unchanged line between them, overlap, as in
//! `git merge-file`.
//!
//! The alignment is a longest common subsequence computed 64 cells at a time after the common
//! prefix and suffix and the lines found on one side only are set aside. Past [`MAX_CELLS`] the
//! middle counts as one change, which can only turn a clean merge into an overlap.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// What a merge does where both sides changed the same lines differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlap {
    /// Give up: the merge has no result.
    Refuse,
    /// Keep the lines of both, the hub's first (as `git merge-file --union`).
    KeepBoth,
}

/// Upper bound on rows times columns of one alignment (one bit each: 64 MiB).
const MAX_CELLS: usize = 1 << 29;

/// One line: its text and its ending (`"\n"`, `"\r\n"`, or `""` for an unfinished last line).
#[derive(Debug, Clone, Copy)]
struct Line<'a> {
    text: &'a str,
    end: &'a str,
}

fn split(text: &str) -> Vec<Line<'_>> {
    text.split_inclusive('\n')
        .map(|l| {
            let body = l
                .strip_suffix("\r\n")
                .or_else(|| l.strip_suffix('\n'))
                .unwrap_or(l);
            Line {
                text: body,
                end: &l[body.len()..],
            }
        })
        .collect()
}

/// Merges the changes `base → hub` and `base → local`. `None` only under [`Overlap::Refuse`], when
/// both sides changed the same lines differently.
#[must_use]
pub fn merge_lines(base: &str, hub: &str, local: &str, overlap: Overlap) -> Option<String> {
    if hub == local || base == local {
        return Some(hub.to_owned());
    }
    if base == hub {
        return Some(local.to_owned());
    }
    merge(&split(base), &split(hub), &split(local), overlap)
}

/// Merges two texts without an ancestor, against the lines they have in common, keeping both
/// sides' other lines. Headings are matched first, so a heading both texts hold in the same order
/// appears once.
#[must_use]
pub(crate) fn merge_common(hub: &str, local: &str) -> String {
    let (h, l) = (split(hub), split(local));
    let mut ids = Ids::default();
    let (hi, li) = (ids.of(&h), ids.of(&l));
    let headings = |lines: &[Line<'_>]| -> Vec<usize> {
        (0..lines.len())
            .filter(|&i| is_heading(lines[i].text))
            .collect()
    };
    let (hh, lh) = (headings(&h), headings(&l));
    let pick = |at: &[usize], ids: &[u32]| at.iter().map(|&i| ids[i]).collect::<Vec<u32>>();
    let mut anchors: Vec<(usize, usize)> = align(&pick(&hh, &hi), &pick(&lh, &li))
        .into_iter()
        .map(|(a, b)| (hh[a], lh[b]))
        .collect();
    anchors.push((h.len(), l.len()));
    let mut base = Vec::new();
    let (mut a, mut b) = (0, 0);
    for (x, y) in anchors {
        for (_, j) in align(&hi[a..x], &li[b..y]) {
            // The local ending as the base's: where the endings differ, the hub's is the change.
            base.push(l[b + j]);
        }
        if x < h.len() {
            base.push(l[y]);
        }
        (a, b) = (x + 1, y + 1);
    }
    // `KeepBoth` always has a result.
    merge(&base, &h, &l, Overlap::KeepBoth).unwrap_or_else(|| hub.to_owned())
}

/// An ATX heading (`#` to `######`, then a space or nothing).
fn is_heading(line: &str) -> bool {
    let rest = line.trim_start_matches('#');
    (1..=6).contains(&(line.len() - rest.len())) && (rest.is_empty() || rest.starts_with(' '))
}

/// Numbers distinct line texts.
#[derive(Default)]
struct Ids<'a>(HashMap<&'a str, u32>);

impl<'a> Ids<'a> {
    fn of(&mut self, lines: &[Line<'a>]) -> Vec<u32> {
        lines
            .iter()
            .map(|l| {
                let next = u32::try_from(self.0.len()).unwrap_or(u32::MAX);
                *self.0.entry(l.text).or_insert(next)
            })
            .collect()
    }
}

/// A changed region: base lines `base` became side lines `side`.
#[derive(Debug, Clone)]
struct Hunk {
    base: Range<usize>,
    side: Range<usize>,
}

/// The changed regions of `pairs`, an alignment of `n` base lines with `m` side lines.
fn hunks(pairs: &[(usize, usize)], n: usize, m: usize) -> Vec<Hunk> {
    let mut out = Vec::new();
    let (mut a, mut b) = (0, 0);
    for &(x, y) in pairs.iter().chain([&(n, m)]) {
        if x > a || y > b {
            out.push(Hunk {
                base: a..x,
                side: b..y,
            });
        }
        (a, b) = (x + 1, y + 1);
    }
    out
}

/// The merged text under construction; a line without an ending gets one when another follows.
struct Out<'a> {
    text: String,
    unfinished: bool,
    newline: &'a str,
}

impl<'a> Out<'a> {
    fn push(&mut self, text: &str, end: &str) {
        if self.unfinished {
            self.text.push_str(self.newline);
        }
        self.text.push_str(text);
        self.text.push_str(end);
        self.unfinished = end.is_empty();
    }

    fn lines(&mut self, lines: &[Line<'a>]) {
        for l in lines {
            self.push(l.text, l.end);
        }
    }
}

fn merge<'a>(
    base: &[Line<'a>],
    hub: &[Line<'a>],
    local: &[Line<'a>],
    overlap: Overlap,
) -> Option<String> {
    let mut ids = Ids::default();
    let (bi, hi, li) = (ids.of(base), ids.of(hub), ids.of(local));
    let hs = hunks(&align(&bi, &hi), bi.len(), hi.len());
    let ls = hunks(&align(&bi, &li), bi.len(), li.len());
    let mut out = Out {
        text: String::new(),
        unfinished: false,
        newline: hub
            .iter()
            .chain(local)
            .map(|l| l.end)
            .find(|e| !e.is_empty())
            .unwrap_or("\n"),
    };
    // Next unread line of each version.
    let (mut b, mut h, mut l) = (0, 0, 0);
    let (mut i, mut j) = (0, 0);
    loop {
        let start = match (hs.get(i), ls.get(j)) {
            (None, None) => base.len(),
            (Some(x), None) => x.base.start,
            (None, Some(y)) => y.base.start,
            (Some(x), Some(y)) => x.base.start.min(y.base.start),
        };
        while b < start {
            let end = if hub[h].end == base[b].end {
                local[l].end
            } else {
                hub[h].end
            };
            out.push(hub[h].text, end);
            (b, h, l) = (b + 1, h + 1, l + 1);
        }
        if i == hs.len() && j == ls.len() {
            return Some(out.text);
        }
        // Take every hunk that touches the region, from either side.
        let (i0, j0) = (i, j);
        let mut end = start;
        loop {
            if let Some(x) = hs.get(i).filter(|x| x.base.start <= end) {
                end = end.max(x.base.end);
                i += 1;
            } else if let Some(y) = ls.get(j).filter(|y| y.base.start <= end) {
                end = end.max(y.base.end);
                j += 1;
            } else {
                break;
            }
        }
        let side_end = |taken: &[Hunk], at: usize| {
            taken
                .last()
                .map_or(at + (end - b), |x| x.side.end + (end - x.base.end))
        };
        let (h_end, l_end) = (side_end(&hs[i0..i], h), side_end(&ls[j0..j], l));
        if j == j0 {
            out.lines(&hub[h..h_end]);
        } else if i == i0 {
            out.lines(&local[l..l_end]);
        } else if hi[h..h_end] == li[l..l_end] {
            out.lines(&hub[h..h_end]);
        } else if overlap == Overlap::Refuse {
            return None;
        } else {
            keep_both(
                &mut out,
                (&hub[h..h_end], &hi[h..h_end]),
                (&local[l..l_end], &li[l..l_end]),
            );
        }
        (b, h, l) = (end, h_end, l_end);
    }
}

/// Writes two versions of one region: lines they share once, the others hub first. Shared lines
/// between two differences count as shared only if they hold a letter or digit, so blocks parted
/// by a blank line stay whole. `git merge-file` also repeats up to three shared lines between two
/// differences; here they are written once, so a heading is not doubled.
fn keep_both<'a>(out: &mut Out<'a>, hub: (&[Line<'a>], &[u32]), local: (&[Line<'a>], &[u32])) {
    let differing = hunks(&align(hub.1, local.1), hub.0.len(), local.0.len());
    let mut joined: Vec<Hunk> = Vec::new();
    for d in differing {
        match joined.last_mut() {
            Some(p)
                if !hub.0[p.base.end..d.base.start]
                    .iter()
                    .any(|l| l.text.contains(char::is_alphanumeric)) =>
            {
                p.base.end = d.base.end;
                p.side.end = d.side.end;
            }
            _ => joined.push(d),
        }
    }
    let mut at = 0;
    for d in joined {
        out.lines(&hub.0[at..d.base.end]);
        out.lines(&local.0[d.side]);
        at = d.base.end;
    }
    out.lines(&hub.0[at..]);
}

/// A longest common subsequence of `a` and `b` as ascending index pairs.
fn align(a: &[u32], b: &[u32]) -> Vec<(usize, usize)> {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a_end, b_end) = (a.len() - suf, b.len() - suf);
    let shared = |side: &[u32], range: Range<usize>, other: &[u32]| -> Vec<usize> {
        let other: HashSet<u32> = other.iter().copied().collect();
        range.filter(|&i| other.contains(&side[i])).collect()
    };
    let rows = shared(a, pre..a_end, &b[pre..b_end]);
    let cols = shared(b, pre..b_end, &a[pre..a_end]);
    let mut out: Vec<(usize, usize)> = (0..pre).map(|i| (i, i)).collect();
    if rows.len().saturating_mul(cols.len()) <= MAX_CELLS {
        let x: Vec<u32> = rows.iter().map(|&i| a[i]).collect();
        let y: Vec<u32> = cols.iter().map(|&j| b[j]).collect();
        out.extend(lcs(&x, &y).into_iter().map(|(i, j)| (rows[i], cols[j])));
    }
    out.extend((0..suf).map(|k| (a_end + k, b_end + k)));
    out
}

/// Bit-parallel LCS (Hyyrö 2004): one bit row per element of `a`, a clear bit marking a column
/// where the length grows; the rows are kept to read the pairs back.
fn lcs(a: &[u32], b: &[u32]) -> Vec<(usize, usize)> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let words = b.len().div_ceil(64);
    let mut at: HashMap<u32, Vec<usize>> = HashMap::new();
    for (j, id) in b.iter().enumerate() {
        at.entry(*id).or_default().push(j);
    }
    let mask_of = |cols: &[usize]| {
        let mut m = vec![0_u64; words];
        for &j in cols {
            m[j / 64] |= 1 << (j % 64);
        }
        m
    };
    // Frequent lines (at most 64 of them) keep their mask; for the others building it is cheap.
    let frequent: HashMap<u32, Vec<u64>> = at
        .iter()
        .filter(|(_, cols)| cols.len() > words)
        .map(|(id, cols)| (*id, mask_of(cols)))
        .collect();
    let mut rows: Vec<u64> = Vec::with_capacity(words * a.len());
    let mut v = vec![u64::MAX; words];
    for id in a {
        let built;
        let m = match frequent.get(id) {
            Some(m) => m,
            None => {
                built = mask_of(at.get(id).map_or(&[][..], Vec::as_slice));
                &built
            }
        };
        let mut carry = false;
        for (v, m) in v.iter_mut().zip(m) {
            let (sum, c1) = v.overflowing_add(*v & m);
            let (sum, c2) = sum.overflowing_add(u64::from(carry));
            carry = c1 || c2;
            *v = sum | (*v & !m);
        }
        rows.extend_from_slice(&v);
    }
    let grows = |i: usize, j: usize| rows[i * words + j / 64] & (1 << (j % 64)) == 0;
    let mut out = Vec::new();
    let (mut i, mut j) = (a.len(), b.len());
    while i > 0 && j > 0 {
        if !grows(i - 1, j - 1) {
            j -= 1;
        } else {
            i -= 1;
            if i == 0 || !grows(i - 1, j - 1) {
                j -= 1;
                out.push((i, j));
            }
        }
    }
    out.reverse();
    out
}
