//! Three-way merge of one note (plan `multi-host-replica` WP-1): the hub's version, the local
//! version and their common ancestor. Pure: no I/O, no clock.
//!
//! - **Frontmatter** merges by key on parsed values, starting from the hub's bytes; a key only the
//!   local side changed arrives with the local bytes of its entry.
//! - **Body** merges by line ([`crate::lines`]).
//! - Where both sides changed the same thing, the hub's version stays and
//!   [`NoteMerge::copy_local`] asks the caller to save the local note beside it. A period note
//!   keeps both sides' body lines instead.
//!
//! Every result is checked: its frontmatter must parse to exactly the merged values, and a comment
//! either side added must be in the result or in the copy. A result that fails is dropped for the
//! hub's whole note plus a copy.

use ofm::frontmatter::JsValue;

use crate::frontmatter::{FmError, FrontmatterDoc, is_blank, span};
use crate::lines::{Overlap, merge_common, merge_lines};

/// How overlapping body changes are settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    /// The hub's whole note stays, the local one becomes a conflict copy.
    Note,
    /// A day, week or month note: the lines of both sides stay, the hub's first.
    Period,
}

/// The outcome of [`merge_note`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteMerge {
    /// The merged note.
    pub text: String,
    /// Something of the local version is not in `text`: save the local note as a conflict copy.
    pub copy_local: bool,
}

/// Merges `hub` and `local`; `base` is their common ancestor, `None` for a note created on both
/// hosts.
#[must_use]
pub fn merge_note(base: Option<&str>, hub: &str, local: &str, kind: NoteKind) -> NoteMerge {
    let whole = |text: &str, copy_local| NoteMerge {
        text: text.to_owned(),
        copy_local,
    };
    if hub == local || base == Some(local) {
        return whole(hub, false);
    }
    if base == Some(hub) {
        return whole(local, false);
    }
    let merged = match (base, kind) {
        (None, NoteKind::Note) => None,
        _ => match (
            Side::read(base.unwrap_or("")),
            Side::read(hub),
            Side::read(local),
        ) {
            (Some(b), Some(h), Some(l)) => merge_sides(base.map(|_| &b), &h, &l, kind),
            (_, h, l) => merge_as_text(base, hub, local, kind, h.is_some() && l.is_some()),
        },
    };
    merged.unwrap_or_else(|| whole(hub, true))
}

fn merge_body(base: Option<&str>, hub: &str, local: &str, kind: NoteKind) -> Option<String> {
    match (base, kind) {
        (Some(b), NoteKind::Note) => merge_lines(b, hub, local, Overlap::Refuse),
        (Some(b), NoteKind::Period) => merge_lines(b, hub, local, Overlap::KeepBoth),
        (None, NoteKind::Period) => Some(merge_common(hub, local)),
        (None, NoteKind::Note) => (hub == local).then(|| hub.to_owned()),
    }
}

/// The merge when a version's frontmatter cannot be edited by key: everything is body text.
fn merge_as_text(
    base: Option<&str>,
    hub: &str,
    local: &str,
    kind: NoteKind,
    sides_parse: bool,
) -> Option<NoteMerge> {
    let text = merge_body(base, hub, local, kind)?;
    let repeats = |t: &str| FrontmatterDoc::new(t).repeats_key();
    if (repeats(&text) && !repeats(hub)) || (sides_parse && Side::read(&text).is_none()) {
        return None;
    }
    Some(NoteMerge {
        text,
        copy_local: false,
    })
}

type Entries = Vec<(String, JsValue)>;

/// One version of the note, split at the end of its frontmatter.
struct Side<'a> {
    head: &'a str,
    body: &'a str,
    doc: FrontmatterDoc,
    entries: Entries,
}

impl<'a> Side<'a> {
    /// `None` when the frontmatter does not parse or cannot be edited by key.
    fn read(text: &'a str) -> Option<Self> {
        let at = span(text).map(|r| r.end);
        let first = text.trim_start_matches('\u{feff}').lines().next();
        if at.is_none() && first == Some("---") {
            return None;
        }
        let (head, body) = text.split_at(at.unwrap_or(0));
        let doc = FrontmatterDoc::new(head);
        doc.keys().ok()?;
        let entries = doc.entries().ok()?;
        Some(Self {
            head,
            body,
            doc,
            entries,
        })
    }

    fn get(&self, key: &str) -> Option<&JsValue> {
        value_of(&self.entries, key)
    }

    fn raw(&self, key: &str) -> Option<&str> {
        self.doc.raw_entry(key)
    }
}

fn value_of<'e>(entries: &'e Entries, key: &str) -> Option<&'e JsValue> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn same_values(a: &Entries, b: &Entries) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| value_of(b, k) == Some(v))
}

fn merge_sides(
    base: Option<&Side<'_>>,
    hub: &Side<'_>,
    local: &Side<'_>,
    kind: NoteKind,
) -> Option<NoteMerge> {
    let body = merge_body(base.map(|b| b.body), hub.body, local.body, kind)?;
    let base_head = base.map_or("", |b| b.head);
    let (mut text, copy_local) = if hub.head == local.head || base_head == local.head {
        (hub.head.to_owned(), false)
    } else if base_head == hub.head {
        (local.head.to_owned(), false)
    } else {
        merge_head(base, hub, local, kind)?
    };
    let expected = FrontmatterDoc::new(text.as_str()).entries().ok()?;
    if !text.is_empty() && !text.ends_with('\n') && !body.is_empty() {
        text.push('\n');
    }
    text.push_str(&body);
    // Body lines must not have become frontmatter, nor the reverse.
    let check = Side::read(&text)?;
    if !same_values(&check.entries, &expected) {
        return None;
    }
    Some(NoteMerge { text, copy_local })
}

/// What happens to one key.
enum Pick {
    Hub,
    Local,
    /// The hub's value, and the local one is lost from the note.
    HubOverLocal,
    List(Vec<JsValue>),
}

fn pick(
    base: Option<&JsValue>,
    hub: Option<&JsValue>,
    local: Option<&JsValue>,
    key: &str,
    kind: NoteKind,
) -> Pick {
    if hub == local || base == local {
        return Pick::Hub;
    }
    if base == hub {
        return Pick::Local;
    }
    // Changed on both sides, to different values.
    let blank = |v: Option<&JsValue>| v.is_none_or(is_blank);
    if key == "read" {
        let truthy = |v| v == Some(&JsValue::Bool(true));
        let unset = |v| blank(v) || v == Some(&JsValue::Bool(false));
        if (truthy(hub) || unset(hub)) && (truthy(local) || unset(local)) {
            return if truthy(local) {
                Pick::Local
            } else {
                Pick::Hub
            };
        }
    }
    if blank(hub) && blank(local) {
        return Pick::Hub;
    }
    let (Some(h), Some(l)) = (hub, local) else {
        return Pick::HubOverLocal;
    };
    if kind == NoteKind::Period && is_blank(h) != is_blank(l) {
        return if is_blank(h) { Pick::Local } else { Pick::Hub };
    }
    match (list(h), list(l)) {
        (Some(h), Some(l)) => {
            let base: Vec<JsValue> = match base {
                Some(JsValue::Arr(a)) => a.clone(),
                Some(v @ JsValue::Str(_)) if !is_blank(v) => vec![v.clone()],
                _ => Vec::new(),
            };
            let mut out: Vec<JsValue> = Vec::new();
            let kept = h.iter().filter(|x| l.contains(x) || !base.contains(x));
            let added = l.iter().filter(|x| !base.contains(x));
            for x in kept.chain(added) {
                if !out.contains(x) {
                    out.push(x.clone());
                }
            }
            Pick::List(out)
        }
        _ => Pick::HubOverLocal,
    }
}

/// The items of a list value; a blank value is an empty list.
fn list(v: &JsValue) -> Option<Vec<JsValue>> {
    match v {
        JsValue::Arr(a) => Some(a.clone()),
        v if is_blank(v) => Some(Vec::new()),
        _ => None,
    }
}

/// Merges the frontmatter blocks by key; `None` when the result would not hold the merged values
/// or would drop a comment the hub added.
fn merge_head(
    base: Option<&Side<'_>>,
    hub: &Side<'_>,
    local: &Side<'_>,
    kind: NoteKind,
) -> Option<(String, bool)> {
    let mut doc = FrontmatterDoc::new(hub.head);
    let mut expected: Entries = hub.entries.clone();
    let mut copy = false;
    let local_only = local
        .entries
        .iter()
        .filter(|(k, _)| hub.get(k).is_none())
        .map(|(k, _)| k);
    for key in hub.entries.iter().map(|(k, _)| k).chain(local_only) {
        let base_raw = base.and_then(|b| b.raw(key));
        let (hub_raw, local_raw) = (hub.raw(key), local.raw(key));
        let base_value = base.and_then(|b| b.get(key));
        let value = match pick(base_value, hub.get(key), local.get(key), key, kind) {
            Pick::HubOverLocal => {
                copy = true;
                continue;
            }
            Pick::Hub => {
                // Same value on both sides, rewritten (quoting, a comment) by the local one only.
                if hub.get(key) == local.get(key)
                    && base_raw.is_some()
                    && hub_raw == base_raw
                    && let Some(raw) = local_raw
                {
                    doc.set_raw_entry(key, raw, None).ok()?;
                }
                continue;
            }
            Pick::Local => {
                match (local.get(key), local_raw) {
                    // The hub rewrote the entry without changing its value: keep that form.
                    (Some(v), _) if hub_raw.is_some() && hub_raw != base_raw && base.is_some() => {
                        set(&mut doc, key, v).ok()?;
                    }
                    (Some(_), Some(raw)) => {
                        let after = anchor(local, &doc, key);
                        doc.set_raw_entry(key, raw, after).ok()?;
                    }
                    _ => {
                        doc.remove(key).ok()?;
                    }
                }
                local.get(key).cloned()
            }
            Pick::List(items) => {
                let merged = JsValue::Arr(items);
                if local.get(key) == Some(&merged) {
                    doc.set_raw_entry(key, local_raw?, None).ok()?;
                } else {
                    set_list(&mut doc, key, hub.get(key), &merged).ok()?;
                }
                Some(merged)
            }
        };
        expected.retain(|(k, _)| k != key);
        expected.extend(value.map(|v| (key.clone(), v)));
    }
    doc.keys().ok()?;
    if !same_values(&doc.entries().ok()?, &expected) {
        return None;
    }
    let text = doc.into_text();
    let base_head = base.map_or("", |b| b.head);
    let drops_comment =
        |side: &str| comments(side).any(|c| !base_head.contains(c) && !text.contains(c));
    if drops_comment(hub.head) {
        return None;
    }
    copy |= drops_comment(local.head);
    Some((text, copy))
}

/// The nearest key before `key` in the local note that `doc` holds too.
fn anchor<'l>(local: &'l Side<'_>, doc: &FrontmatterDoc, key: &str) -> Option<&'l str> {
    let present = doc.keys().ok()?;
    local
        .entries
        .iter()
        .map(|(k, _)| k.as_str())
        .take_while(|k| *k != key)
        .filter(|k| present.iter().any(|p| p == k))
        .last()
}

/// [`FrontmatterDoc::set`] through its smallest edit, which keeps a trailing comment.
fn set(doc: &mut FrontmatterDoc, key: &str, value: &JsValue) -> Result<(), FmError> {
    if let Some((range, with)) = doc.set_edit(key, value)? {
        let mut text = doc.text().to_owned();
        text.replace_range(range, &with);
        *doc = FrontmatterDoc::new(text);
    }
    Ok(())
}

/// Writes a merged list over the hub's: items are appended where the hub's all stay.
fn set_list(
    doc: &mut FrontmatterDoc,
    key: &str,
    hub: Option<&JsValue>,
    merged: &JsValue,
) -> Result<(), FmError> {
    if let (Some(JsValue::Arr(h)), JsValue::Arr(m)) = (hub, merged)
        && !h.is_empty()
        && m.starts_with(h)
    {
        for item in &m[h.len()..] {
            doc.append_to_list(key, item)?;
        }
        return Ok(());
    }
    doc.set(key, merged).map(|_| ())
}

/// The comments of a frontmatter block, whole-line and trailing. A ` #` inside a quoted value
/// counts too, which can only cause a needless copy.
fn comments(head: &str) -> impl Iterator<Item = &str> {
    head.lines().filter_map(|line| {
        let t = line.trim();
        if t.starts_with('#') {
            return Some(t);
        }
        t.find(" #").map(|i| &t[i + 1..])
    })
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;
