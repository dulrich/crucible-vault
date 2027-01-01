//! The main part of a post's public page (plan `teaser-page-fetch`, D47): the one `<main>`
//! element, else the one `<article>`. String-level like the crate's other HTML scans. Everything
//! that is not removed or an image or link address stays byte for byte. Anything ambiguous or
//! unclosed gives `None`, never a guess. Every slice is cut next to an ASCII delimiter, so no
//! input can split a character.

use std::ops::Range;

use crate::html::attr;

/// A complete start or end tag.
struct Tag {
    /// The `<` up to and including the `>`.
    span: Range<usize>,
    name: Range<usize>,
    closing: bool,
    attrs: Vec<Attr>,
}

struct Attr {
    name: Range<usize>,
    /// The name through the value.
    span: Range<usize>,
    /// The value, quotes included.
    value: Option<Range<usize>>,
}

impl Tag {
    fn is(&self, s: &str, name: &str) -> bool {
        s[self.name.clone()].eq_ignore_ascii_case(name)
    }

    fn opens(&self, s: &str, name: &str) -> bool {
        !self.closing && self.is(s, name)
    }

    fn closes(&self, s: &str, name: &str) -> bool {
        self.closing && self.is(s, name)
    }
}

enum Markup {
    /// The offset of a `<!--`.
    Comment(usize),
    Tag(Tag),
}

fn skip(b: &[u8], mut i: usize, f: impl Fn(u8) -> bool) -> usize {
    while i < b.len() && f(b[i]) {
        i += 1;
    }
    i
}

fn space(c: u8) -> bool {
    c.is_ascii_whitespace()
}

/// The tag starting at the `<` at `at`; `None` when it is not complete. A `>` inside a quoted
/// attribute value does not end the tag.
fn read_tag(s: &str, at: usize) -> Option<Tag> {
    let b = s.as_bytes();
    let closing = b.get(at + 1) == Some(&b'/');
    let start = at + 1 + usize::from(closing);
    if !b.get(start)?.is_ascii_alphabetic() {
        return None;
    }
    let mut i = skip(b, start, |c| !space(c) && c != b'/' && c != b'>');
    let name = start..i;
    let mut attrs = Vec::new();
    loop {
        i = skip(b, i, |c| space(c) || c == b'/');
        if *b.get(i)? == b'>' {
            return Some(Tag {
                span: at..i + 1,
                name,
                closing,
                attrs,
            });
        }
        let first = i;
        i = skip(b, i + 1, |c| !space(c) && !matches!(c, b'/' | b'>' | b'='));
        let attr_name = first..i;
        let eq = skip(b, i, space);
        let mut value = None;
        if b.get(eq) == Some(&b'=') {
            let from = skip(b, eq + 1, space);
            i = match *b.get(from)? {
                q @ (b'"' | b'\'') => from + 2 + b[from + 1..].iter().position(|c| *c == q)?,
                _ => skip(b, from, |c| !space(c) && c != b'>'),
            };
            value = Some(from..i);
        }
        attrs.push(Attr {
            name: attr_name,
            span: first..i,
            value,
        });
    }
}

/// The next comment or complete tag at or after `from`. An unfinished tag ends the scan.
fn next_markup(s: &str, mut from: usize) -> Option<Markup> {
    loop {
        let at = from + s.get(from..)?.find('<')?;
        let rest = &s.as_bytes()[at + 1..];
        if rest.starts_with(b"!--") {
            return Some(Markup::Comment(at));
        }
        match rest {
            [b'!' | b'?', ..] => from = at + s[at..].find('>')? + 1,
            [c, ..] | [b'/', c, ..] if c.is_ascii_alphabetic() => {
                return read_tag(s, at).map(Markup::Tag);
            }
            _ => from = at + 1,
        }
    }
}

/// The complete tags of `s`, which has no comments left.
fn tags(s: &str) -> Vec<Tag> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(Markup::Tag(t)) = next_markup(s, from) {
        from = t.span.end;
        out.push(t);
    }
    out
}

/// The offset after the end tag of the raw-text element `name` whose content starts at `from`.
fn raw_end(s: &str, mut from: usize, name: &str) -> Option<usize> {
    loop {
        let at = from + s[from..].find("</")?;
        if let Some(t) = read_tag(s, at).filter(|t| t.is(s, name)) {
            return Some(t.span.end);
        }
        from = at + 2;
    }
}

/// `html` without comments, scripts and styles; `None` when one of them never closes.
fn strip_raw(html: &str) -> Option<String> {
    let mut out = String::with_capacity(html.len());
    let (mut kept, mut from) = (0, 0);
    while let Some(m) = next_markup(html, from) {
        let (start, end) = match m {
            Markup::Comment(at) => (at, at + 2 + html[at + 2..].find("-->")? + 3),
            Markup::Tag(t) => match ["script", "style"].into_iter().find(|n| t.opens(html, n)) {
                Some(name) => (t.span.start, raw_end(html, t.span.end, name)?),
                None => {
                    from = t.span.end;
                    continue;
                }
            },
        };
        out.push_str(&html[kept..start]);
        (kept, from) = (end, end);
    }
    out.push_str(&html[kept..]);
    Some(out)
}

/// `part` without its `<nav>` elements and with the image and link addresses resolved.
fn clean_part(part: &str, resolve: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut out = String::with_capacity(part.len());
    let (mut kept, mut depth) = (0, 0usize);
    for t in tags(part) {
        if t.opens(part, "nav") {
            if depth == 0 {
                out.push_str(&part[kept..t.span.start]);
            }
            depth += 1;
        } else if t.closes(part, "nav") && depth > 0 {
            depth -= 1;
            if depth == 0 {
                kept = t.span.end;
            }
        } else if depth == 0 {
            let wanted = if t.opens(part, "img") {
                "src"
            } else if t.opens(part, "a") {
                "href"
            } else {
                continue;
            };
            let Some(a) = t
                .attrs
                .iter()
                .find(|a| part[a.name.clone()].eq_ignore_ascii_case(wanted))
            else {
                continue;
            };
            let (Some(value), Some(raw)) =
                (a.value.clone(), attr(&part[a.span.clone()], wanted, &['>']))
            else {
                continue;
            };
            if let Some(new) = resolve(&raw.trim().replace("&amp;", "&")) {
                out.push_str(&part[kept..value.start]);
                out.push('"');
                out.push_str(&new.replace('&', "&amp;").replace('"', "&quot;"));
                out.push('"');
                kept = value.end;
            }
        }
    }
    if depth > 0 {
        return None;
    }
    out.push_str(&part[kept..]);
    Some(out)
}

/// The inner HTML of the page's one `<main>`, or, on a page without `<main>`, of its one
/// `<article>`: comments, scripts, styles and navigation removed, and every `img src` and
/// `a href` replaced by what `resolve` answers for it (`None` leaves the attribute as it is).
/// `None` when there is no such single element or an element never closes.
#[must_use]
pub fn main_part(html: &str, resolve: impl Fn(&str) -> Option<String>) -> Option<String> {
    let text = strip_raw(html)?;
    let tags = tags(&text);
    let name = if tags.iter().any(|t| t.opens(&text, "main")) {
        "main"
    } else {
        "article"
    };
    let mut opens = tags.iter().filter(|t| t.opens(&text, name));
    let open = opens.next()?;
    if opens.next().is_some() {
        return None;
    }
    let close = tags
        .iter()
        .find(|t| t.closes(&text, name) && t.span.start >= open.span.end)?;
    clean_part(&text[open.span.end..close.span.start], resolve)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(html: &str) -> Option<String> {
        main_part(html, |_| None)
    }

    #[test]
    fn one_main_else_one_article() {
        let page = "<html><body><header>h</header><MAIN class=x><p>a</p></Main><footer>f</footer>";
        assert_eq!(part(page).as_deref(), Some("<p>a</p>"));
        assert_eq!(
            part("<article><p>b</p></article>").as_deref(),
            Some("<p>b</p>")
        );
        assert_eq!(
            part("<main><article>c</article></main>").as_deref(),
            Some("<article>c</article>")
        );
        assert_eq!(part("<div>none</div>"), None);
        assert_eq!(part("<main>a</main><main>b</main>"), None);
        assert_eq!(part("<article>a</article><article>b</article>"), None);
        assert_eq!(part("<mainframe>a</mainframe>"), None);
        assert_eq!(
            part("<mainframe></mainframe><main>a</main>").as_deref(),
            Some("a")
        );
    }

    #[test]
    fn comments_scripts_styles_and_navigation_are_dropped() {
        let page = "<!-- <main> --><script>var s = '<main>';</script><style>/* <main> */</style>\
            <main><!-- c --><p>a</p><nav><a href=x>p</a><NAV>in</NAV>tail</nav><script>s()</script>\
            <p>b</p></main>";
        assert_eq!(part(page).as_deref(), Some("<p>a</p><p>b</p>"));
    }

    #[test]
    fn code_blocks_stay_byte_for_byte() {
        let code = "<pre><code class=\"a>b\">if a &lt; b && c > d {\n\t\u{e9} &amp; <span>x</span>\n}\n</code></pre>";
        assert_eq!(
            main_part(&format!("<main>{code}</main>"), |v| Some(v.to_owned())).as_deref(),
            Some(code)
        );
    }

    #[test]
    fn addresses_are_resolved_quoted_or_not() {
        let resolve = |v: &str| (v != "keep").then(|| format!("R({v})"));
        let page = "<main><img alt=\"a > src=no\" src=' p.png?a=1&amp;b=2 '><a href=q/r >l</a>\
            <A HREF = \"say&quot;\">m</A><a href=keep>k</a><a name=n>n</a><link href=z></main>";
        assert_eq!(
            main_part(page, resolve).as_deref(),
            Some(
                "<img alt=\"a > src=no\" src=\"R(p.png?a=1&amp;b=2)\"><a href=\"R(q/r)\" >l</a>\
                 <A HREF = \"R(say&amp;quot;)\">m</A><a href=keep>k</a><a name=n>n</a><link href=z>"
            )
        );
        assert_eq!(
            main_part("<main><a href=x>l</a></main>", |_| Some("\"".into())).as_deref(),
            Some("<a href=\"&quot;\">l</a>")
        );
    }

    #[test]
    fn unclosed_elements_give_nothing() {
        for page in [
            "<main><p>a</p>",
            "<article>a",
            "<main><nav>a</main>",
            "<main><nav><nav></nav></main>",
            "<main>a</main><script>x",
            "<main>a</main><style>x",
            "<main>a</main><!-- x",
            "<main><a href=\"x>a</a></main>",
        ] {
            assert_eq!(part(page), None, "{page}");
        }
    }

    #[test]
    fn no_prefix_of_a_page_panics() {
        let page = "<!DOCTYPE html><html><!-- \u{e9} --><script>'\u{2019}'</script><main \u{e9}=\u{fc}>\
            <nav>\u{2014}</nav><img src=\u{e9}.png alt='\u{1f600}'><a href=\"\u{fc}/&amp;\">\u{e9}</a>\
            < \u{e9} </\u{e9}></main><\u{e9}>";
        for (i, _) in page.char_indices() {
            let _ = main_part(&page[..i], |v| Some(v.to_owned()));
        }
        assert!(main_part(page, |v| Some(v.to_owned())).is_some());
    }
}
