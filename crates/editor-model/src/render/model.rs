//! The render-model tree (no iced, no I/O).

use crate::props::Property;

/// Inline style flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub strong: bool,
    pub em: bool,
    pub strike: bool,
    pub highlight: bool,
}

/// An inline span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text {
        text: String,
        style: Style,
    },
    Code(String),
    WikiLink {
        target: String,
        fragment: Option<String>,
        alias: Option<String>,
    },
    Link {
        url: String,
        label: String,
    },
    Tag(String),
    FootnoteRef {
        name: String,
        ix: u32,
    },
    LineBreak,
}

/// Column alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

/// Callout fold marker: `+` (foldable, open) or `-` (foldable, folded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    Open,
    Folded,
}

/// One list item; `task` is the status char (`' '`, `x`, `>`, `-`, `/`, …) for task items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub task: Option<char>,
    /// The 0-based line of a task item in the lowered note's full source (frontmatter
    /// included) — the toggle target. `None` for non-tasks and for every item inside
    /// transcluded content (display-only, audit M1).
    pub line: Option<usize>,
    pub children: Vec<Block>,
}

/// An image: `![[img.png|300]]` or `![alt|300](src)`, as a block or inside a table cell.
/// `remote` = a URI with a scheme (never fetched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub src: String,
    pub alt: String,
    pub width: Option<u32>,
    pub remote: bool,
    /// Outer link href for `[![alt](src)](href)`; `None` for a bare image.
    pub link: Option<String>,
}

/// Plan round-25 WP-2: one part of a table cell, in source order — a maximal run of inlines,
/// or an [`Image`]. Lowering never emits two adjacent `Inlines` parts; a text-only cell is one
/// `Inlines` part, an empty cell has no parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellPart {
    Inlines(Vec<Inline>),
    Image(Image),
}

/// A table cell's parts (inline runs and images, in source order).
pub type Cell = Vec<CellPart>;

/// A block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    List {
        ordered: bool,
        start: usize,
        items: Vec<ListItem>,
    },
    Table {
        header: Vec<Cell>,
        rows: Vec<Vec<Cell>>,
        alignments: Vec<Align>,
    },
    Callout {
        /// WP-R10 (review D2): the callout's identity for fold state, stamped once by
        /// [`stamp_callouts`] after transclusion (0 until then); see there for the scheme.
        id: usize,
        kind: String,
        title: Option<String>,
        fold: Option<Fold>,
        children: Vec<Block>,
    },
    /// Fenced/indented code; `$$…$$` display math lowers to `lang = "math"`.
    CodeBlock {
        lang: String,
        text: String,
    },
    BlockQuote(Vec<Block>),
    ThematicBreak,
    Image(Image),
    /// `![[note#frag]]`; `content` is filled by [`transclude`] (`None` = not loaded/unresolved).
    Transclusion {
        target: String,
        fragment: Option<String>,
        content: Option<Vec<Block>>,
    },
    /// Plan round-14 WP-3: `![[file.pdf]]` (any embed classified external) — a file card that
    /// opens the file with the system opener.
    FileEmbed {
        target: String,
    },
    /// Plan round-15 WP-4: `![[file.pdf#page=N|width]]` — page `page` (1-based) rendered
    /// inline; `width` is the `|<width>` alias, as for an image embed.
    PdfEmbed {
        target: String,
        page: u32,
        width: Option<u32>,
    },
    /// Plan remote-media-sprint WP-5: a remote non-image media reference (an HTML block that is
    /// exactly one `<video>`/`<audio>`/`<iframe>` element), drawn as a card that opens `url`.
    RemoteMedia {
        url: String,
        kind: RemoteCardKind,
    },
    /// A `crucible-view` fence (one-line body `<file>#<name>`), rendered by WP-7's hook.
    ViewFence {
        file: String,
        name: String,
    },
}

/// WP-R10 (review D2): stamps every [`Block::Callout`] of `model` (blocks, then footnotes;
/// transcluded content included) with its fold identity. Call once per fresh model, after
/// transclusion. The id hashes where the callout comes from (the host note, or the transclusion
/// `target#fragment` it was embedded through), its content (kind, title, fold marker and
/// children) and its occurrence index among callouts of the same origin and content, so an edit
/// elsewhere in the note leaves an untouched callout's id alone and two callouts never share
/// one (a hash clash probes to the next free id). Known limit: inserting a callout identical
/// (content and origin) to an existing one above it renumbers the later copies.
pub fn stamp_callouts(model: &mut RenderModel) {
    let mut st = Stamper::default();
    st.blocks(&mut model.blocks, "");
    for f in &mut model.footnotes {
        st.blocks(&mut f.blocks, "");
    }
}

#[derive(Default)]
struct Stamper {
    seen: std::collections::HashMap<u64, usize>,
    used: std::collections::HashSet<usize>,
}

fn hash_of(parts: &[&str], n: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (parts, n).hash(&mut h);
    h.finish()
}

impl Stamper {
    fn blocks(&mut self, blocks: &mut [Block], origin: &str) {
        for b in blocks {
            match b {
                Block::Callout {
                    id,
                    kind,
                    title,
                    fold,
                    children,
                } => {
                    let mut body = children.clone();
                    scrub(&mut body);
                    let sig = format!("{kind}\0{title:?}\0{fold:?}\0{body:?}");
                    let key = hash_of(&[origin, &sig], 0);
                    let occ = self.seen.entry(key).or_insert(0);
                    let mut want = hash_of(&[origin, &sig], *occ + 1) as usize;
                    *occ += 1;
                    while !self.used.insert(want) {
                        want = want.wrapping_add(1);
                    }
                    *id = want;
                    self.blocks(children, origin);
                }
                Block::BlockQuote(c) => self.blocks(c, origin),
                Block::List { items, .. } => {
                    for it in items {
                        self.blocks(&mut it.children, origin);
                    }
                }
                Block::Transclusion {
                    target,
                    fragment,
                    content: Some(c),
                } => {
                    let o = format!("{target}#{}", fragment.as_deref().unwrap_or(""));
                    self.blocks(c, &o);
                }
                _ => {}
            }
        }
    }
}

/// Strips what an edit elsewhere moves (nested ids, task source lines) so a callout's content
/// signature depends on its own text only.
fn scrub(blocks: &mut [Block]) {
    for b in blocks {
        match b {
            Block::Callout { id, children, .. } => {
                *id = 0;
                scrub(children);
            }
            Block::BlockQuote(c) => scrub(c),
            Block::List { items, .. } => items.iter_mut().for_each(|i| {
                i.line = None;
                scrub(&mut i.children);
            }),
            Block::Transclusion {
                content: Some(c), ..
            } => scrub(c),
            _ => {}
        }
    }
}

/// A footnote definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootnoteDef {
    pub name: String,
    pub blocks: Vec<Block>,
}

/// A lowered note.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderModel {
    /// The parsed frontmatter, in key order (empty when absent or unparseable).
    pub properties: Vec<Property>,
    pub blocks: Vec<Block>,
    /// Source provenance (plan editor-ui-round-3 WP-5, block granularity): `block_lines[i]` is
    /// the 0-based line range (end exclusive) of `blocks[i]` in the lowered note's full source
    /// (frontmatter included). Blocks split out of one source block share its range.
    pub block_lines: Vec<std::ops::Range<usize>>,
    pub footnotes: Vec<FootnoteDef>,
}

impl RenderModel {
    /// The index of the top-level block whose source lines contain `line`, if any.
    pub fn block_at_line(&self, line: usize) -> Option<usize> {
        self.block_lines.iter().position(|r| r.contains(&line))
    }

    /// plan editor-ui-round-3 WP-6 (place-keeping): the block to show at the top for source
    /// `line` — the one containing it ([`Self::block_at_line`]), else the first block after it
    /// (blank lines, frontmatter), else the last block.
    pub fn block_for_line(&self, line: usize) -> Option<usize> {
        self.block_at_line(line)
            .or_else(|| self.block_lines.iter().position(|r| r.start > line))
            .or_else(|| self.block_lines.len().checked_sub(1))
    }
}

/// Lowering options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowerOptions {
    /// `![[note]]` becomes a [`Block::Transclusion`]; when false it lowers to a wiki-link (the
    /// depth cap inside transcluded content).
    pub transclude: bool,
}

impl Default for LowerOptions {
    fn default() -> Self {
        Self { transclude: true }
    }
}

/// Plan remote-media-sprint WP-5: which card a remote non-image reference is drawn as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCardKind {
    /// A video page or video file.
    Video,
    /// An X/Twitter post.
    Post,
    /// An audio file.
    Audio,
    /// A PDF.
    Pdf,
    /// Any other iframe-style embed.
    Embed,
}

impl RemoteCardKind {
    /// The card kind of a remote URL, or `None` for an image / unknown URL (those keep the
    /// remote-image placeholder).
    pub fn from_url(url: &str) -> Option<Self> {
        use cv_text::RemoteKind as K;
        match cv_text::classify_remote(url) {
            K::VideoPage { .. } | K::VideoFile => Some(Self::Video),
            K::Post => Some(Self::Post),
            K::AudioFile => Some(Self::Audio),
            K::Pdf => Some(Self::Pdf),
            K::Embed => Some(Self::Embed),
            K::Image | K::Unknown => None,
        }
    }
}
