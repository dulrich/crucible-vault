//! The schema-driven form model (plan `editor-settings-tab` WP-3): a pure walk from a
//! `cv_schema` [`Node`] and a [`ConfigDoc`] to a flat list of [`Row`]s, which
//! [`super::widgets::render`] turns into iced elements.
//!
//! Flat rows (with a nesting `depth`) keep the page one cheap column; record lists and
//! compound map entries are collapsed to a summary row by default ([`FormState::expanded`]),
//! the main lever for the Actions page's open time. Rows are plain data, so tests inspect what a
//! page shows without a renderer.
//!
//! Edits go through [`DocEdit`](super::DocEdit) on the file's [`ConfigDoc`] (comments, key order
//! and unknown keys survive); typing-level UI state (number drafts, chip/new-key/rename drafts,
//! the path field showing suggestions) lives in [`FormState`] and never reaches the file.

use cv_schema::toml_edit::{Item, Value};
use cv_schema::{
    ConfigDoc, Default as Dflt, Field, FieldError, Node, Path, Record, RefKind, Seg, Summary, Union,
};

use super::ScalarValue;
pub use super::form_state::{ActiveTa, FormState, TaTarget, draft_key};
pub use super::pickers::Picker;

/// Keys a summary row reads, in preference order.
const SUMMARY_KEYS: [&str; 10] = [
    "channel", "id", "name", "label", "key", "action", "agent", "path", "folder", "file",
];

/// What a row shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// A section heading (nested record / list / map).
    Heading,
    /// A single-line text field. `picker`: a typeahead source (WP-4); `mono`:
    /// expression (monospace, never evaluated).
    Text {
        value: String,
        placeholder: String,
        mono: bool,
        picker: Option<Picker>,
        required: bool,
    },
    Toggle {
        value: bool,
    },
    /// A number field; `text` is the draft or the TOML value. `step`: the −/+ stepper of a
    /// bounded node (Decision 3).
    Number {
        text: String,
        placeholder: String,
        float: bool,
        step: Option<Step>,
    },
    /// A closed choice: seg-group when ≤4 choices, else a pick list.
    Enum {
        choices: &'static [&'static str],
        value: Option<String>,
        required: bool,
        /// The schema default, shown as the selection while the key is absent; picking it removes
        /// the key (a default is never written).
        default: Option<&'static str>,
    },
    /// String-list chips (add/remove); `choices` non-empty → pick from them.
    Chips {
        items: Vec<String>,
        choices: &'static [&'static str],
        draft: String,
        /// A typeahead source for the adder (WP-4; chips then show picker labels).
        picker: Option<Picker>,
    },
    /// A value the form does not render: its TOML text, read-only.
    ReadOnly {
        toml: String,
    },
    /// One list item's summary row.
    Item {
        list: Path,
        index: usize,
        len: usize,
        summary: String,
        expanded: bool,
        /// Whether up/down controls show (`false` for the display-sorted Sources lists).
        reorder: bool,
    },
    /// "Add" under a list (`union`: pick the new item's kind).
    AddItem {
        list: Path,
        len: usize,
        union: Option<&'static Union>,
    },
    /// A tagged union's kind picker.
    Variant {
        union: &'static Union,
        tag: Option<String>,
    },
    /// One map entry's key row (rename / remove; `collapsible` for compound values).
    MapKey {
        map: Path,
        key: String,
        draft: String,
        collapsible: bool,
        expanded: bool,
        /// A typeahead source for the key (round-10 WP-6).
        picker: Option<Picker>,
    },
    /// "Add key" under a map.
    AddKey {
        map: Path,
        draft: String,
        /// A typeahead source for the new key (round-10 WP-6).
        picker: Option<Picker>,
        /// The map's entry node (a new key starts as its `empty_item`).
        value: &'static Node,
    },
}

/// A bounded number's stepper: the value each button writes (`None` = disabled at a bound).
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub dec: Option<ScalarValue>,
    pub inc: Option<ScalarValue>,
}

/// The stepper of a bounded `node` (`None` when unbounded) whose stored value is `item`:
/// steps from the stored value (else the default, else the lower bound), clamped into the
/// bounds first. An integer steps by `step` (default 1) and clamps; a number steps by `step`
/// (default 0.1), rounds to hundredths and is disabled past a bound — the old Editor page's
/// `step_i` / `step_f`.
pub fn stepper(
    node: &Node,
    item: Option<&Item>,
    dflt: Option<Dflt>,
    step: Option<f64>,
) -> Option<Step> {
    let (lo, hi) = node.bounds()?;
    #[allow(clippy::cast_precision_loss)]
    let stored = item.and_then(|i| i.as_integer().map(|v| v as f64).or_else(|| i.as_float()));
    #[allow(clippy::cast_precision_loss)]
    let dflt = match dflt {
        Some(Dflt::Int(v)) => Some(v as f64),
        Some(Dflt::Float(v)) => Some(v),
        _ => None,
    };
    let v = stored.or(dflt).unwrap_or(lo).clamp(lo, hi);
    Some(match node {
        Node::Int { .. } => {
            #[allow(clippy::cast_possible_truncation)]
            let (v, d) = (
                v.round() as i64,
                step.map_or(1, |s| (s.round() as i64).max(1)),
            );
            #[allow(clippy::cast_possible_truncation)]
            let (lo, hi) = (lo as i64, hi as i64);
            let at = |n: i64| {
                let n = n.clamp(lo, hi);
                (n != v).then_some(ScalarValue::Int(n))
            };
            Step {
                dec: at(v.saturating_sub(d)),
                inc: at(v.saturating_add(d)),
            }
        }
        _ => {
            let d = step.unwrap_or(0.1);
            let at = |n: f64| {
                let n = (n * 100.0).round() / 100.0;
                (n >= lo - 1e-4 && n <= hi + 1e-4 && (n - v).abs() > 1e-6)
                    .then_some(ScalarValue::Float(n.clamp(lo, hi)))
            };
            Step {
                dec: at(v - d),
                inc: at(v + d),
            }
        }
    })
}

/// One form row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub depth: u16,
    /// The document path the row edits.
    pub path: Path,
    pub label: String,
    pub help: &'static str,
    pub kind: Kind,
    /// Inline errors at this path.
    pub errors: Vec<String>,
}

/// Walk context.
pub struct Ctx<'a> {
    pub file: &'a str,
    pub doc: &'a ConfigDoc,
    pub errors: &'a [FieldError],
    pub form: &'a FormState,
}

/// The rows of a whole file under `schema`.
pub fn rows(cx: &Ctx<'_>, schema: &'static Node) -> Vec<Row> {
    let mut out = Vec::new();
    match schema {
        Node::Record(r) => record_rows(cx, &Path::root(), r, None, 0, &mut out),
        Node::Map(inner) => map_rows(cx, &Path::root(), inner, &Leaf::bare(""), 0, &mut out),
        n => node_rows(cx, &Path::root(), n, &Leaf::bare("File"), 0, &mut out),
    }
    out
}

struct Leaf {
    label: &'static str,
    help: &'static str,
    default: Option<Dflt>,
    required: bool,
    hint: Option<RefKind>,
    key_hint: Option<RefKind>,
    step: Option<f64>,
}

impl Leaf {
    fn bare(label: &'static str) -> Self {
        Self {
            label,
            help: "",
            default: None,
            required: false,
            hint: None,
            key_hint: None,
            step: None,
        }
    }

    fn of(f: &Field) -> Self {
        Self {
            label: f.label,
            help: f.help,
            default: f.default,
            required: f.required,
            hint: f.hint,
            key_hint: f.key_hint,
            step: f.step,
        }
    }
}

fn errors_at(cx: &Ctx<'_>, p: &Path) -> Vec<String> {
    cx.errors
        .iter()
        .filter(|e| &e.path == p)
        .map(|e| e.message.clone())
        .collect()
}

fn row(cx: &Ctx<'_>, depth: u16, p: &Path, label: String, help: &'static str, kind: Kind) -> Row {
    Row {
        depth,
        path: p.clone(),
        label,
        help,
        kind,
        errors: errors_at(cx, p),
    }
}

/// The TOML text of an item, trimmed (read-only display).
pub fn toml_text(item: &Item) -> String {
    match item {
        Item::Value(v) => {
            let mut v = v.clone();
            v.decor_mut().clear();
            v.to_string().trim().to_owned()
        }
        Item::Table(t) => {
            let s = t.to_string();
            let s = s.trim();
            if s.is_empty() {
                "{}".to_owned()
            } else {
                s.to_owned()
            }
        }
        Item::ArrayOfTables(a) => {
            let parts: Vec<String> = a.iter().map(|t| t.to_string().trim().to_owned()).collect();
            parts.join("\n---\n")
        }
        Item::None => String::new(),
    }
}

fn read_only(cx: &Ctx<'_>, p: &Path, leaf: &Leaf, depth: u16, out: &mut Vec<Row>) {
    let toml = cx
        .doc
        .get(p)
        .map_or_else(|| "(not set)".to_owned(), toml_text);
    out.push(row(
        cx,
        depth,
        p,
        leaf.label.to_owned(),
        leaf.help,
        Kind::ReadOnly { toml },
    ));
}

fn dflt_text(d: Option<Dflt>) -> String {
    match d {
        Some(Dflt::Str(s)) => s.to_owned(),
        Some(Dflt::Int(i)) => i.to_string(),
        Some(Dflt::Float(f)) => f.to_string(),
        Some(Dflt::Bool(b)) => b.to_string(),
        Some(Dflt::StrList(l)) => l.join(", "),
        None => String::new(),
    }
}

/// The choice a closed-choice row shows as selected: the stored value, else the schema default.
pub fn enum_shown(value: Option<&str>, default: Option<&str>) -> Option<String> {
    value.or(default).map(str::to_owned)
}

/// The edit for picking `choice` on a closed-choice row at `path`: picking the selected stored
/// value of an optional field clears it, picking the schema default of an optional field removes
/// the key (a default is never written), anything else sets it.
pub fn enum_pick(
    path: &Path,
    value: Option<&str>,
    required: bool,
    default: Option<&str>,
    choice: &str,
) -> super::DocEdit {
    if !required && (value == Some(choice) || default == Some(choice)) {
        super::DocEdit::Remove(path.clone())
    } else {
        super::DocEdit::Set(path.clone(), ScalarValue::Str(choice.to_owned()))
    }
}

fn is_table(item: &Item) -> bool {
    item.is_table_like()
}

fn is_list(item: &Item) -> bool {
    matches!(item, Item::ArrayOfTables(_) | Item::Value(Value::Array(_)))
}

/// Rows for one value of shape `node` at `p`.
fn node_rows(
    cx: &Ctx<'_>,
    p: &Path,
    node: &'static Node,
    leaf: &Leaf,
    depth: u16,
    out: &mut Vec<Row>,
) {
    let item = cx.doc.get(p);
    let label = || {
        if leaf.required {
            format!("{} *", leaf.label)
        } else {
            leaf.label.to_owned()
        }
    };
    match node {
        Node::Record(r) => {
            if item.is_some_and(|i| !is_table(i)) {
                return read_only(cx, p, leaf, depth, out);
            }
            out.push(row(cx, depth, p, label(), leaf.help, Kind::Heading));
            record_rows(cx, p, r, None, depth + 1, out);
        }
        Node::Union(u) => {
            if item.is_some_and(|i| !is_table(i)) {
                return read_only(cx, p, leaf, depth, out);
            }
            out.push(row(cx, depth, p, label(), leaf.help, Kind::Heading));
            union_rows(cx, p, u, depth + 1, out);
        }
        Node::List(inner) => {
            if item.is_some_and(|i| !is_list(i)) {
                return read_only(cx, p, leaf, depth, out);
            }
            out.push(row(cx, depth, p, label(), leaf.help, Kind::Heading));
            list_rows(cx, p, inner, depth + 1, out);
        }
        Node::Map(inner) => {
            if item.is_some_and(|i| !is_table(i)) {
                return read_only(cx, p, leaf, depth, out);
            }
            out.push(row(cx, depth, p, label(), leaf.help, Kind::Heading));
            map_rows(cx, p, inner, leaf, depth + 1, out);
        }
        Node::FreeTable => read_only(cx, p, leaf, depth, out),
        Node::Str | Node::Path | Node::Folder | Node::Expr | Node::Filter => {
            let value = match item {
                None => String::new(),
                Some(i) => match i.as_str() {
                    Some(s) => s.to_owned(),
                    None => return read_only(cx, p, leaf, depth, out),
                },
            };
            out.push(row(
                cx,
                depth,
                p,
                label(),
                leaf.help,
                Kind::Text {
                    value,
                    placeholder: dflt_text(leaf.default),
                    mono: matches!(node, Node::Expr | Node::Filter),
                    picker: super::pickers::for_field(node, leaf.hint),
                    required: leaf.required,
                },
            ));
        }
        Node::Bool => {
            let value = match item {
                None => matches!(leaf.default, Some(Dflt::Bool(true))),
                Some(i) => match i.as_bool() {
                    Some(b) => b,
                    None => return read_only(cx, p, leaf, depth, out),
                },
            };
            out.push(row(
                cx,
                depth,
                p,
                label(),
                leaf.help,
                Kind::Toggle { value },
            ));
        }
        Node::Int { .. } | Node::Float { .. } => {
            let float = matches!(node, Node::Float { .. });
            let draft = cx.form.draft(cx.file, &draft_key("num", p));
            let text = match (draft, item) {
                (Some(d), _) => d.to_owned(),
                (None, None) => String::new(),
                (None, Some(i)) => {
                    let ok = i.as_integer().is_some() || (float && i.as_float().is_some());
                    if !ok {
                        return read_only(cx, p, leaf, depth, out);
                    }
                    toml_text(i)
                }
            };
            let mut r = row(
                cx,
                depth,
                p,
                label(),
                leaf.help,
                Kind::Number {
                    placeholder: dflt_text(leaf.default),
                    float,
                    text: text.clone(),
                    step: stepper(node, item, leaf.default, leaf.step),
                },
            );
            if draft.is_some() && !text.trim().is_empty() && parse_number(&text, float).is_none() {
                r.errors.push("not a number (not applied)".into());
            }
            out.push(r);
        }
        Node::Enum(choices) => {
            let value = match item {
                None => None,
                Some(i) => match i.as_str() {
                    Some(s) => Some(s.to_owned()),
                    None => return read_only(cx, p, leaf, depth, out),
                },
            };
            out.push(row(
                cx,
                depth,
                p,
                label(),
                leaf.help,
                Kind::Enum {
                    choices,
                    value,
                    required: leaf.required,
                    default: match leaf.default {
                        Some(Dflt::Str(s)) => Some(s),
                        _ => None,
                    },
                },
            ));
        }
        Node::StrList { .. } | Node::Chords => {
            let items = match item {
                None => Vec::new(),
                Some(_) => match cx.doc.get_str_list(p) {
                    Some(l) => l,
                    None => return read_only(cx, p, leaf, depth, out),
                },
            };
            let choices = match node {
                Node::StrList { choices, .. } => *choices,
                _ => &[],
            };
            let draft = cx
                .form
                .draft(cx.file, &draft_key("chip", p))
                .unwrap_or_default()
                .to_owned();
            out.push(row(
                cx,
                depth,
                p,
                label(),
                leaf.help,
                Kind::Chips {
                    items,
                    choices,
                    draft,
                    picker: super::pickers::for_field(node, leaf.hint),
                },
            ));
        }
    }
}

/// A number typed into a field: an integer when it parses as one (a float field accepts int
/// input), else a float when `float`.
pub fn parse_number(s: &str, float: bool) -> Option<Value> {
    let s = s.trim();
    if let Ok(i) = s.parse::<i64>() {
        return Some(i.into());
    }
    if float && let Ok(f) = s.parse::<f64>() {
        return f.is_finite().then(|| f.into());
    }
    None
}

/// The rows of the list item at `item` (`publication[2]`) under `schema`, one level in, exactly
/// as the generic form shows them when that item is expanded (plan sources-publication-model
/// WP-6: the Sources overview reuses them for an expanded record). Empty when `item` is not a
/// list item of the schema.
pub fn item_rows(cx: &Ctx<'_>, schema: &'static Node, item: &Path) -> Vec<Row> {
    let mut node = schema;
    for seg in &item.0 {
        node = match (node, seg) {
            (Node::Record(r), Seg::Key(k)) => match r.field(k) {
                Some(f) => &f.node,
                None => return Vec::new(),
            },
            (Node::List(inner), Seg::Index(_)) => inner,
            _ => return Vec::new(),
        };
    }
    let mut out = Vec::new();
    children(cx, item, node, &Leaf::bare("Item"), 1, &mut out);
    out
}

/// The fields of record `r` at `p` (`skip`: a union tag key), then any keys the schema does not
/// know, read-only.
fn record_rows(
    cx: &Ctx<'_>,
    p: &Path,
    r: &'static Record,
    skip: Option<&str>,
    depth: u16,
    out: &mut Vec<Row>,
) {
    for f in r.fields {
        node_rows(cx, &p.key(f.key), &f.node, &Leaf::of(f), depth, out);
    }
    for k in cx.doc.keys(p) {
        if r.field(&k).is_some() || skip == Some(k.as_str()) {
            continue;
        }
        let kp = p.key(&k);
        let toml = cx.doc.get(&kp).map(toml_text).unwrap_or_default();
        out.push(row(
            cx,
            depth,
            &kp,
            k,
            "not in the schema; kept as is",
            Kind::ReadOnly { toml },
        ));
    }
}

fn union_rows(cx: &Ctx<'_>, p: &Path, u: &'static Union, depth: u16, out: &mut Vec<Row>) {
    let tag = cx.doc.get_str(&p.key(u.tag)).map(str::to_owned);
    out.push(row(
        cx,
        depth,
        &p.key(u.tag),
        "Kind *".to_owned(),
        "Switching keeps the fields both kinds declare",
        Kind::Variant {
            union: u,
            tag: tag.clone(),
        },
    ));
    match tag.as_deref().and_then(|t| u.variant(t)) {
        Some(v) => record_rows(cx, p, v.record, Some(u.tag), depth, out),
        None => {
            // Unknown or missing kind: every other key is shown read-only.
            for k in cx.doc.keys(p) {
                if k == u.tag {
                    continue;
                }
                let kp = p.key(&k);
                let toml = cx.doc.get(&kp).map(toml_text).unwrap_or_default();
                out.push(row(cx, depth, &kp, k, "", Kind::ReadOnly { toml }));
            }
        }
    }
}

/// The summary text of a list item / map entry.
pub fn summary(doc: &ConfigDoc, p: &Path, node: &Node, index: usize) -> String {
    let mut parts = Vec::new();
    if let Node::Union(u) = node
        && let Some(t) = doc.get_str(&p.key(u.tag))
    {
        parts.push(u.variant(t).map_or(t, |v| v.label).to_owned());
    }
    for k in SUMMARY_KEYS {
        if let Some(s) = doc.get_str(&p.key(k))
            && !s.is_empty()
        {
            parts.push(s.to_owned());
            break;
        }
    }
    if parts.is_empty()
        && let Node::Record(r) = node
        && let Some(Summary::Arrow(a, b)) = r.summary
        && let (Some(a), Some(b)) = (doc.get_str(&p.key(a)), doc.get_str(&p.key(b)))
        && !a.is_empty()
        && !b.is_empty()
    {
        parts.push(format!("{a} \u{2192} {b}"));
    }
    if parts.is_empty() {
        if let Some(i) = doc.get(p)
            && !i.is_table_like()
        {
            return toml_text(i);
        }
        parts.push(format!("#{}", index + 1));
    }
    parts.join(" · ")
}

fn children(
    cx: &Ctx<'_>,
    p: &Path,
    node: &'static Node,
    leaf: &Leaf,
    depth: u16,
    out: &mut Vec<Row>,
) {
    match node {
        Node::Record(r) => {
            if cx.doc.get(p).is_some_and(|i| !is_table(i)) {
                return read_only(cx, p, leaf, depth, out);
            }
            record_rows(cx, p, r, None, depth, out);
        }
        Node::Union(u) => {
            if cx.doc.get(p).is_some_and(|i| !is_table(i)) {
                return read_only(cx, p, leaf, depth, out);
            }
            union_rows(cx, p, u, depth, out);
        }
        n => node_rows(cx, p, n, leaf, depth, out),
    }
}

fn compound(node: &Node) -> bool {
    matches!(
        node,
        Node::Record(_) | Node::Union(_) | Node::List(_) | Node::Map(_)
    )
}

/// Lists shown display-sorted with no reorder controls, as `(file, list shape)`; a shape is the
/// path with every index written `[]` (round-17 Decision 5, extending round-10 Decision 7). The
/// file's row order carries first-match semantics, so the sort is display-only. Every other list
/// (Action steps / params / starters, Pipelines lists, Editor `nav_links`, a view's lists) stays
/// manual with ↑↓.
const SORTED_LISTS: [(&str, &str); 11] = [
    (PROVIDERS_PATH, "provider"),
    (PROVIDERS_PATH, "provider[].models"),
    (SOURCES_PATH, "youtube"),
    (SOURCES_PATH, "blog"),
    (SOURCES_PATH, "newsletter"),
    (SOURCES_PATH, "serial"),
    (SOURCES_PATH, "publication"),
    (SCHEDULES_PATH, "schedule"),
    (ACTIONS_PATH, "action"),
    (BOOKMARKS_PATH, "bookmark"),
    (CAPTURES_PATH, "capture"),
];

/// Maps shown key-sorted (case-insensitive, ties by file order), as `(file, map shape)`; `""` is
/// the file root. Sorted by the stored key, never the rename draft, so a row does not jump while
/// its key is being typed.
const SORTED_MAPS: [(&str, &str); 3] = [
    (KINDS_PATH, "kinds"),
    (AGENTS_PATH, ""),
    (EDITOR_PATH, "keys"),
];

const PROVIDERS_PATH: &str = cv_schema::config_path!("providers.toml");
const SOURCES_PATH: &str = cv_schema::config_path!("sources.toml");
const SCHEDULES_PATH: &str = cv_schema::config_path!("schedules.toml");
const ACTIONS_PATH: &str = cv_schema::config_path!("actions.toml");
const BOOKMARKS_PATH: &str = cv_schema::config_path!("bookmarks.toml");
const CAPTURES_PATH: &str = cv_schema::config_path!("captures.toml");
const KINDS_PATH: &str = cv_schema::config_path!("kinds.toml");
const AGENTS_PATH: &str = cv_schema::config_path!("agents.toml");
const EDITOR_PATH: &str = cv_schema::config_path!("editor.toml");

/// `p` with every list index written `[]` (`provider[2].models` → `provider[].models`).
fn shape(p: &Path) -> String {
    let mut s = String::new();
    for seg in &p.0 {
        match seg {
            Seg::Key(k) => {
                if !s.is_empty() {
                    s.push('.');
                }
                s.push_str(k);
            }
            Seg::Index(_) => s.push_str("[]"),
        }
    }
    s
}

/// Whether the list at `p` in `file` is display-sorted without reorder controls.
pub fn sorted_list(file: &str, p: &Path) -> bool {
    let sh = shape(p);
    SORTED_LISTS.iter().any(|(f, s)| *f == file && *s == sh)
}

/// Whether the map at `p` in `file` is shown key-sorted.
pub fn sorted_map(file: &str, p: &Path) -> bool {
    let sh = shape(p);
    SORTED_MAPS.iter().any(|(f, s)| *f == file && *s == sh)
}

/// The order list items are shown in: file order, or (`sorted`) case-insensitive by each item's
/// name (`names[i]`), ties by file index. Entries are file indices.
pub fn display_order(names: &[String], sorted: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..names.len()).collect();
    if sorted {
        order.sort_by_cached_key(|&i| (names[i].to_lowercase(), i));
    }
    order
}

/// Each item's display name: its non-empty `name`, else its summary.
fn list_names(doc: &ConfigDoc, list: &Path, summaries: &[String]) -> Vec<String> {
    summaries
        .iter()
        .enumerate()
        .map(|(i, summary)| {
            doc.get_str(&list.index(i).key("name"))
                .filter(|s| !s.is_empty())
                .map_or_else(|| summary.clone(), str::to_owned)
        })
        .collect()
}

/// The order the list at `list` (item schema `inner`) is shown in right now.
pub fn current_order(doc: &ConfigDoc, list: &Path, inner: &Node) -> Vec<usize> {
    let summaries: Vec<String> = (0..doc.len(list))
        .map(|i| summary(doc, &list.index(i), inner, i))
        .collect();
    display_order(&list_names(doc, list, &summaries), true)
}

fn list_rows(cx: &Ctx<'_>, p: &Path, inner: &'static Node, depth: u16, out: &mut Vec<Row>) {
    let len = cx.doc.len(p);
    let sorted = sorted_list(cx.file, p);
    let summaries: Vec<String> = (0..len)
        .map(|i| summary(cx.doc, &p.index(i), inner, i))
        .collect();
    let names = list_names(cx.doc, p, &summaries);
    for i in cx.form.list_order(cx.file, p, &names, sorted) {
        let ip = p.index(i);
        let expanded = cx.form.is_expanded(cx.file, &ip);
        out.push(row(
            cx,
            depth,
            &ip,
            String::new(),
            "",
            Kind::Item {
                list: p.clone(),
                index: i,
                len,
                summary: summaries[i].clone(),
                expanded,
                reorder: !sorted,
            },
        ));
        if expanded {
            children(cx, &ip, inner, &Leaf::bare("Item"), depth + 1, out);
        }
    }
    let union = match inner {
        Node::Union(u) => Some(*u),
        _ => None,
    };
    out.push(row(
        cx,
        depth,
        p,
        String::new(),
        "",
        Kind::AddItem {
            list: p.clone(),
            len,
            union,
        },
    ));
}

fn map_rows(
    cx: &Ctx<'_>,
    p: &Path,
    inner: &'static Node,
    leaf: &Leaf,
    depth: u16,
    out: &mut Vec<Row>,
) {
    let collapsible = compound(inner);
    let picker = leaf
        .key_hint
        .and_then(|h| super::pickers::for_field(&Node::Str, Some(h)));
    let value_leaf = Leaf {
        hint: leaf.hint,
        ..Leaf::bare("Value")
    };
    let mut keys = cx.doc.keys(p);
    if sorted_map(cx.file, p) {
        keys.sort_by_cached_key(|k| k.to_lowercase());
    }
    for k in keys {
        let kp = p.key(&k);
        let expanded = !collapsible || cx.form.is_expanded(cx.file, &kp);
        let draft = cx
            .form
            .draft(cx.file, &draft_key("rename", &kp))
            .unwrap_or(&k)
            .to_owned();
        out.push(row(
            cx,
            depth,
            &kp,
            String::new(),
            "",
            Kind::MapKey {
                map: p.clone(),
                key: k.clone(),
                draft,
                collapsible,
                expanded,
                picker,
            },
        ));
        if expanded {
            children(cx, &kp, inner, &value_leaf, depth + 1, out);
        }
    }
    let draft = cx
        .form
        .draft(cx.file, &draft_key("newkey", p))
        .unwrap_or_default()
        .to_owned();
    out.push(row(
        cx,
        depth,
        p,
        String::new(),
        "",
        Kind::AddKey {
            map: p.clone(),
            draft,
            picker,
            value: inner,
        },
    ));
}

/// Every display string of `rows` (labels, values, summaries, read-only TOML) — what a page
/// shows, for tests.
pub fn shown_text(rows: &[Row]) -> Vec<String> {
    let mut v = Vec::new();
    for r in rows {
        v.push(r.label.clone());
        match &r.kind {
            Kind::Text { value, .. } => v.push(value.clone()),
            Kind::Number { text, .. } => v.push(text.clone()),
            Kind::Enum { value, .. } => v.extend(value.clone()),
            Kind::Chips { items, .. } => v.extend(items.iter().cloned()),
            Kind::ReadOnly { toml } => v.push(toml.clone()),
            Kind::Item { summary, .. } => v.push(summary.clone()),
            Kind::Variant { tag, .. } => v.extend(tag.clone()),
            Kind::MapKey { key, .. } => v.push(key.clone()),
            Kind::Heading | Kind::Toggle { .. } | Kind::AddItem { .. } | Kind::AddKey { .. } => {}
        }
    }
    v
}
