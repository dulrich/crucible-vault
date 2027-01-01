//! One publication record per publication (plan `sources-publication-model` WP-1).
//!
//! `[[publication]]` carries everything one publication is matched by (feeds, mail senders and
//! list ids, clip hosts, URL prefixes, an author, a YouTube channel id). The legacy tables still
//! load through [`legacy`]. [`SourcesConfig::by_mail`], [`SourcesConfig::by_feed`] and
//! [`SourcesConfig::by_channel`] resolve tracker items. A note or clip resolves through one order,
//! [`SourcesConfig::matches`]: any record's URL prefix, then any record's host (canonical form),
//! then a prefix-less record's author, the first record in config order winning each step.
//! [`SourcesConfig::resolve`] is its first match (typed [`PubMatch`]), [`SourcesConfig::by_note`]
//! that match's publication and [`SourcesConfig::by_host`] its host step alone.

mod learned;
pub(crate) mod legacy;

pub use learned::{LearnedRow, feed_link_host, foreign_link_host};

use serde::{Deserialize, Serialize};

use crate::pipelines::{
    BlogCanon, BodyMode, Priority, SerialStatus, SourcesConfig, author_key, publication_of,
};
use cv_text::mail_match::{mail_matches, normalize_list_id, substack_host};
use cv_text::url_canon::{bare_host_name, canonical_bare_host, configured_host, http_host};

/// The `from` matcher field of a `[[publication]]` record.
pub const FIELD_FROM: &str = "from";
/// The `list_id` matcher field.
pub const FIELD_LIST_ID: &str = "list_id";
/// The `feeds` matcher field.
pub const FIELD_FEEDS: &str = "feeds";
/// The `hosts` matcher field.
pub const FIELD_HOSTS: &str = "hosts";
/// The `prefix` matcher field.
pub const FIELD_PREFIX: &str = "prefix";
/// The `channel_id` matcher field.
pub const FIELD_CHANNEL_ID: &str = "channel_id";
/// The `author` field (a matcher when no prefix is set).
pub const FIELD_AUTHOR: &str = "author";

/// The legacy per-type table names, in display order.
pub const LEGACY_TABLE_NAMES: [&str; 4] = ["youtube", "blog", "newsletter", "serial"];

/// One `[[publication]]` record. Scalars are `None` when unset (the reader applies the default:
/// [`Publication::priority`], [`Publication::method`], …); `works` absent means "the kind
/// default" (plan WP-5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    /// Display name (unique, non-empty).
    pub name: String,
    /// Publication name shown in the Author column (default: `name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    /// The `kinds.toml` kind its items file as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Display author; matches by author only when no prefix is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Works-view status (default `active`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SerialStatus>,
    /// Tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Priority (default `normal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// Listed in the Works view; absent = the kind default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub works: Option<bool>,
    /// RSS/Atom feed URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feeds: Vec<String>,
    /// Feed fetch method (default `rss`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Feed post-id canonicalization (default `auto`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canon: Option<BlogCanon>,
    /// Feed body mode (default `auto`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<BodyMode>,
    /// Body phrases (case-insensitive) marking a post or mail incomplete.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paywall_markers: Vec<String>,
    /// Mail sender matchers: `a@b.example` or `@b.example`, case-insensitive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<String>,
    /// Mail `List-Id` matchers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub list_id: Vec<String>,
    /// Web-clip hosts (`www.` ignored).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// Source-URL prefixes; when any is set the record matches clips by prefix alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefix: Vec<String>,
    /// YouTube channel id (`UC…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// The entitlement the user holds (default `free`; plan intake-stage-jobs WP-6): an item whose
    /// known access is above it is closed as not purchased.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
}

/// A publication's tier (`free`, `paid`, `founding`; default `free`), owned by `cv-protocol`.
pub use cv_protocol::Tier;

/// How a note or clip matched a publication record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PubMatch<'a> {
    /// A non-blank prefix of the record starts the source (the record's author is ignored).
    Prefix(&'a Publication),
    /// The source's host is one of the record's [`Publication::hosts`]; `feed` is the record's
    /// feed on that host, else its first feed.
    Host {
        /// The record.
        publication: &'a Publication,
        /// The feed the item is contained under.
        feed: Option<&'a str>,
    },
    /// A prefix-less record whose author equals one of the note's.
    Author(&'a Publication),
}

impl<'a> PubMatch<'a> {
    /// The matched record.
    #[must_use]
    pub fn publication(self) -> &'a Publication {
        match self {
            Self::Prefix(p) | Self::Host { publication: p, .. } | Self::Author(p) => p,
        }
    }
}

pub(crate) fn nonblank(s: &str) -> Option<&str> {
    Some(s.trim()).filter(|s| !s.is_empty())
}

pub(crate) fn bare_host(h: &str) -> Option<String> {
    bare_host_name(h)
}

fn feed_host(link: &str) -> Option<String> {
    http_host(link.trim()).and_then(|h| bare_host(&h))
}

impl Publication {
    /// The `publication` frontmatter value (`short`, else `name`).
    #[must_use]
    pub fn publication(&self) -> &str {
        publication_of(self.short.as_deref(), &self.name)
    }

    /// The priority (default `normal`).
    #[must_use]
    pub fn priority(&self) -> Priority {
        self.priority.unwrap_or_default()
    }

    /// The feed fetch method (default `rss`).
    #[must_use]
    pub fn method(&self) -> &str {
        self.method.as_deref().unwrap_or("rss")
    }

    /// The Works-view status (default `active`).
    #[must_use]
    pub fn status(&self) -> SerialStatus {
        self.status.unwrap_or_default()
    }

    /// The feed post-id canonicalization (default `auto`).
    #[must_use]
    pub fn canon(&self) -> BlogCanon {
        self.canon.unwrap_or_default()
    }

    /// The feed body mode (default `auto`).
    #[must_use]
    pub fn body(&self) -> BodyMode {
        self.body.unwrap_or_default()
    }

    /// The tier (default `free`).
    #[must_use]
    pub fn tier(&self) -> Tier {
        self.tier.unwrap_or_default()
    }

    /// The kind its items file as (default `blog`, the old `[[newsletter]]` default).
    #[must_use]
    pub fn kind_or_blog(&self) -> &str {
        self.kind.as_deref().and_then(nonblank).unwrap_or("blog")
    }

    /// Every host of the record, as written: each feed's host (paired with that feed), then each
    /// non-blank `hosts` entry, trimmed (paired with `None`). Callers compare in their own
    /// `www.`-free lowercase form.
    pub fn hosts(&self) -> impl Iterator<Item = (String, Option<&str>)> {
        self.feeds
            .iter()
            .filter_map(|f| http_host(f.trim()).map(|h| (h, Some(f.as_str()))))
            .chain(
                self.hosts
                    .iter()
                    .filter_map(|h| nonblank(h).map(|h| (h.to_owned(), None))),
            )
    }

    /// The record's feed whose host is `host` (`www.` ignored), else its first feed: the blog
    /// tracker key a mail or clip of this publication is contained under.
    #[must_use]
    pub fn feed_for_host(&self, host: Option<&str>) -> Option<&str> {
        host.and_then(|h| self.feed_on_host(h))
            .or_else(|| self.feeds.first().map(|f| f.trim()))
    }

    /// The record's feed whose host is `host` (`www.` ignored), with no fallback.
    #[must_use]
    pub fn feed_on_host(&self, host: &str) -> Option<&str> {
        let want = bare_host(host)?;
        self.feeds
            .iter()
            .find(|f| feed_host(f).is_some_and(|h| h == want))
            .map(|f| f.trim())
    }

    /// Whether the record matches notes by URL prefix or author (a work record).
    #[must_use]
    pub fn is_work(&self) -> bool {
        self.prefixes().next().is_some() || self.author.as_deref().and_then(nonblank).is_some()
    }

    /// Whether [`Self::work_match`] matches.
    #[must_use]
    pub fn matches_note(&self, authors: &[&str], source: &str) -> bool {
        self.work_match(authors, source).is_some()
    }

    /// The work matcher: a record with any non-blank prefix matches by prefix alone (some prefix
    /// starts the trimmed `source`); else one whose author equals one of `authors` (normalized by
    /// `author_key`); else nothing.
    fn work_match(&self, authors: &[&str], source: &str) -> Option<PubMatch<'_>> {
        let src = source.trim();
        if self.prefixes().next().is_some() {
            return self
                .prefixes()
                .any(|p| src.starts_with(p))
                .then_some(PubMatch::Prefix(self));
        }
        self.author_key()
            .is_some_and(|w| authors.iter().any(|c| author_key(c) == w))
            .then_some(PubMatch::Author(self))
    }

    /// The host step for one record: `host` (`canonical_bare_host` form) is the canonical host of
    /// one of its feeds or a `hosts` entry through `configured_host`; contained under its feed on
    /// that host, else its first feed.
    fn host_match(&self, host: &str) -> Option<PubMatch<'_>> {
        let on_host = |f: &&String| canonical_bare_host(f.trim()).as_deref() == Some(host);
        let feed = self.feeds.iter().find(on_host);
        let hit = feed.is_some()
            || self
                .hosts
                .iter()
                .filter_map(|h| nonblank(h))
                .any(|h| configured_host(h).as_deref() == Some(host));
        hit.then(|| PubMatch::Host {
            publication: self,
            feed: feed.or_else(|| self.feeds.first()).map(|f| f.trim()),
        })
    }

    fn author_key(&self) -> Option<String> {
        self.author
            .as_deref()
            .map(author_key)
            .filter(|a| !a.is_empty())
    }

    /// Whether some matcher is set (feeds, from, list_id, hosts, prefix, channel_id, author).
    #[must_use]
    pub fn has_matcher(&self) -> bool {
        let any = |v: &[String]| v.iter().any(|s| nonblank(s).is_some());
        any(&self.feeds)
            || any(&self.from)
            || any(&self.list_id)
            || any(&self.hosts)
            || any(&self.prefix)
            || self.channel_id.as_deref().and_then(nonblank).is_some()
            || self.author.as_deref().and_then(nonblank).is_some()
    }

    pub(crate) fn prefixes(&self) -> impl Iterator<Item = &str> {
        self.prefix.iter().filter_map(|p| nonblank(p))
    }
}

impl SourcesConfig {
    /// Every publication record in order (`[[publication]]` rows, then legacy rows folded in
    /// table order blog, newsletter, serial, youtube).
    #[must_use]
    pub fn publications(&self) -> &[Publication] {
        &self.folded
    }

    /// The load notice of a fold that merged legacy rows (one per file), else `None`. Surfaced as
    /// a load notice by `ConfigSet::notices` (never an error).
    #[must_use]
    pub fn fold_notice(&self) -> Option<String> {
        self.notice.clone()
    }

    /// The publication a mail belongs to: the first record whose `from` (exact address or
    /// `@domain` suffix, case-insensitive) or `list_id` (normalized) matches, else the first
    /// record with a feed on the message's `<pub>.substack.com` host, else, for such a Substack
    /// message only, the one record with a feed on the host of `list_post` (the post link of
    /// `List-Post`); two or more records on that host match nothing.
    #[must_use]
    pub fn by_mail(
        &self,
        from_addr: &str,
        list_id: Option<&str>,
        list_post: Option<&str>,
    ) -> Option<&Publication> {
        let list = list_id.map(normalize_list_id).filter(|l| !l.is_empty());
        if let Some(p) = self
            .folded
            .iter()
            .find(|p| mail_matches(from_addr, list.as_deref(), &p.from, &p.list_id))
        {
            return Some(p);
        }
        let host = substack_host(from_addr, list_id)?;
        let host = bare_host(&host)?;
        if let Some(p) = self.folded.iter().find(|p| p.feed_on_host(&host).is_some()) {
            return Some(p);
        }
        let posted = feed_host(list_post?)?;
        let mut on_host = self
            .folded
            .iter()
            .filter(|p| p.feed_on_host(&posted).is_some());
        let first = on_host.next()?;
        on_host.next().is_none().then_some(first)
    }

    /// The first record (in order) with a non-blank prefix that starts the trimmed `source`.
    #[must_use]
    pub fn by_prefix(&self, source: &str) -> Option<&Publication> {
        let src = source.trim();
        self.folded
            .iter()
            .find(|p| p.prefixes().any(|pre| src.starts_with(pre)))
    }

    /// Every record a note (its `author` entries and `source` URL) matches, in the one order:
    /// each record (config order) with a non-blank prefix that starts the trimmed source, then
    /// each record (config order) on the source's `canonical_bare_host` ([`Self::by_host`]), then
    /// each prefix-less record whose author equals one of the note's (`[[ ]]` and `#` ignored).
    /// A record matched by more than one step appears once per step.
    pub fn matches<'a, 'b>(
        &'a self,
        authors: &'b [&'b str],
        source: &'b str,
    ) -> impl Iterator<Item = PubMatch<'a>> + use<'a, 'b> {
        let src = source.trim();
        let host = canonical_bare_host(src);
        let keys: Vec<String> = authors.iter().map(|a| author_key(a)).collect();
        let prefix = self
            .folded
            .iter()
            .filter(move |p| p.prefixes().any(|pre| src.starts_with(pre)))
            .map(PubMatch::Prefix);
        let hosts = host.into_iter().flat_map(move |h| self.host_matches(h));
        let author = self
            .folded
            .iter()
            .filter(move |p| {
                p.prefixes().next().is_none() && p.author_key().is_some_and(|w| keys.contains(&w))
            })
            .map(PubMatch::Author);
        prefix.chain(hosts).chain(author)
    }

    /// The record a note belongs to: the first of [`Self::matches`].
    #[must_use]
    pub fn resolve(&self, authors: &[&str], source: &str) -> Option<PubMatch<'_>> {
        self.matches(authors, source).next()
    }

    /// Every record (config order) the note matches by [`Publication::matches_note`]: its prefix,
    /// else its author (the fanfic title's serial pick).
    pub fn work_matches<'a, 'b>(
        &'a self,
        authors: &'b [&'b str],
        source: &'b str,
    ) -> impl Iterator<Item = PubMatch<'a>> + use<'a, 'b> {
        self.folded
            .iter()
            .filter_map(move |p| p.work_match(authors, source))
    }

    /// The publication a note belongs to: the record of [`Self::resolve`].
    #[must_use]
    pub fn by_note(&self, authors: &[&str], source: &str) -> Option<&Publication> {
        self.resolve(authors, source).map(PubMatch::publication)
    }

    fn host_matches(&self, host: String) -> impl Iterator<Item = PubMatch<'_>> {
        self.folded.iter().filter_map(move |p| p.host_match(&host))
    }

    /// The host step of [`Self::matches`] alone: the first record (config order) one of whose
    /// feeds has the canonical host `host` (`canonical_bare_host` form) or one of whose `hosts`
    /// entries is `host` through `configured_host`, contained under its feed on that host, else
    /// its first feed.
    #[must_use]
    pub fn by_host(&self, host: &str) -> Option<PubMatch<'_>> {
        self.host_matches(host.to_owned()).next()
    }

    /// The publication whose feeds include `link` (trimmed, exact).
    #[must_use]
    pub fn by_feed(&self, link: &str) -> Option<&Publication> {
        let link = link.trim();
        self.folded
            .iter()
            .find(|p| p.feeds.iter().any(|f| f.trim() == link))
    }

    /// Every `(feed link, record)` pair, records in order and feeds in record order.
    pub fn feeds(&self) -> impl Iterator<Item = (&str, &Publication)> {
        self.folded
            .iter()
            .flat_map(|p| p.feeds.iter().map(move |f| (f.as_str(), p)))
    }

    /// Every record with a YouTube channel id, as `(id, record)`.
    pub fn channels(&self) -> impl Iterator<Item = (&str, &Publication)> {
        self.folded
            .iter()
            .filter_map(|p| p.channel_id.as_deref().map(|c| (c.trim(), p)))
    }

    /// The publication with YouTube channel id `id`.
    #[must_use]
    pub fn by_channel(&self, id: &str) -> Option<&Publication> {
        let id = id.trim();
        self.folded
            .iter()
            .find(|p| p.channel_id.as_deref().map(str::trim) == Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<SourcesConfig, String> {
        SourcesConfig::from_table(&s.parse::<toml::Table>().unwrap())
    }

    fn one(c: &SourcesConfig) -> &Publication {
        assert_eq!(c.publications().len(), 1, "{:?}", c.publications());
        &c.publications()[0]
    }

    #[test]
    fn tier_parses_defaults_to_free_round_trips_and_rejects_unknown() {
        let base = "[[publication]]\nname = \"P\"\nfeeds = [\"https://p.example/feed\"]\n";
        let c = parse(base).unwrap();
        assert_eq!(one(&c).tier, None);
        assert_eq!(one(&c).tier(), Tier::Free);
        let ser = toml::to_string(one(&c)).unwrap();
        assert!(!ser.contains("tier"), "{ser}");
        for t in [Tier::Free, Tier::Paid, Tier::Founding] {
            let c = parse(&format!("{base}tier = \"{}\"\n", t.as_str())).unwrap();
            assert_eq!(one(&c).tier(), t);
            let ser = toml::to_string(one(&c)).unwrap();
            let back: Publication = toml::from_str(&ser).unwrap();
            assert_eq!(&back, one(&c));
        }
        let e = parse(&format!("{base}tier = \"gold\"\n")).unwrap_err();
        assert!(e.contains("gold") && e.contains("founding"), "{e}");
    }

    #[test]
    fn newsletter_and_serial_fold_with_serial_kind_over_the_default() {
        let c = parse(
            "[[newsletter]]\nname = \"P\"\nfrom = [\"@p.example\"]\ntags = [\"a\"]\n[[serial]]\nname = \"P\"\nprefix = [\"https://p.example/s/\"]\nkind = \"fanfic\"\nworks = true\n",
        )
        .unwrap();
        let p = one(&c);
        assert_eq!(p.kind.as_deref(), Some("fanfic"));
        assert_eq!(p.from, ["@p.example"]);
        assert_eq!(p.prefix, ["https://p.example/s/"]);
        assert_eq!(p.works, Some(true));
        assert!(c.fold_notice().unwrap().contains("newsletter+serial"));
        // Explicit newsletter kind wins over the serial's, and the notice says so.
        let c = parse(
            "[[newsletter]]\nname = \"P\"\nfrom = [\"@p.example\"]\nkind = \"post\"\n[[serial]]\nname = \"P\"\nauthor = \"A\"\nkind = \"fanfic\"\n",
        )
        .unwrap();
        assert_eq!(one(&c).kind.as_deref(), Some("post"));
        assert!(c.fold_notice().unwrap().contains("keeps newsletter kind"));
    }

    #[test]
    fn blog_and_newsletter_fold_by_name_and_by_blog_link() {
        for nl in [
            "name = \"B\"\nfrom = [\"b@b.example\"]",
            "name = \"B Letter\"\nblog = \"B\"\nfrom = [\"b@b.example\"]",
        ] {
            let c = parse(&format!(
                "[[blog]]\nname = \"B\"\nlink = \"https://b.example/feed\"\npaywall_markers = [\"x\"]\n[[newsletter]]\n{nl}\npaywall_markers = [\"x\", \"y\"]\n"
            ))
            .unwrap();
            let p = one(&c);
            assert_eq!(p.name, "B");
            assert_eq!(p.feeds, ["https://b.example/feed"]);
            assert_eq!(p.from, ["b@b.example"]);
            assert_eq!(p.paywall_markers, ["x", "y"]);
            assert_eq!(p.kind.as_deref(), Some("blog"));
        }
    }

    #[test]
    fn blog_and_serial_and_two_newsletters_fold() {
        let c = parse(
            "[[blog]]\nname = \"B\"\nlink = \"https://b.example/feed\"\n[[serial]]\nname = \"S\"\nshort = \"B\"\nauthor = \"Ann\"\nkind = \"fanfic\"\n",
        )
        .unwrap();
        let p = one(&c);
        assert_eq!(p.author.as_deref(), Some("Ann"));
        assert_eq!(p.publication(), "B");
        let c = parse(
            "[[newsletter]]\nname = \"N1\"\nshort = \"N\"\nfrom = [\"a@n.example\"]\n[[newsletter]]\nname = \"N2\"\nshort = \"N\"\nlist_id = \"l.n.example\"\n",
        )
        .unwrap();
        let p = one(&c);
        assert_eq!(p.name, "N1");
        assert_eq!(p.list_id, ["l.n.example"]);
        assert_eq!(c.origins()[0].len(), 2);
    }

    #[test]
    fn conflicting_scalars_and_works_are_load_errors() {
        let e = parse(
            "[[blog]]\nname = \"B\"\nlink = \"https://b.example/feed\"\npriority = \"high\"\n[[youtube]]\nchannel = \"B\"\nid = \"UC1\"\npriority = \"low\"\n",
        )
        .unwrap_err();
        assert!(e.contains("\"B\"") && e.contains("`priority`"), "{e}");
        let e = parse(
            "[[newsletter]]\nname = \"N\"\nfrom = [\"a@n.example\"]\nkind = \"post\"\n[[newsletter]]\nname = \"M\"\nshort = \"N\"\nfrom = [\"b@n.example\"]\nkind = \"essay\"\n",
        )
        .unwrap_err();
        assert!(e.contains("`kind`"), "{e}");
        let e = parse(
            "[[publication]]\nname = \"P\"\nauthor = \"A\"\nworks = false\n[[serial]]\nname = \"P\"\nauthor = \"A\"\nworks = true\n",
        )
        .unwrap_err();
        assert!(e.contains("`works`"), "{e}");
    }

    #[test]
    fn invariant_errors() {
        // No matcher.
        assert!(
            parse("[[publication]]\nname = \"P\"\nkind = \"blog\"\n")
                .unwrap_err()
                .contains("matcher")
        );
        // Empty and duplicate names.
        assert!(parse("[[publication]]\nname = \" \"\nauthor = \"A\"\n").is_err());
        assert!(
            parse("[[publication]]\nname = \"P\"\nauthor = \"A\"\n[[publication]]\nname = \"P\"\nauthor = \"B\"\n")
                .unwrap_err()
                .contains("duplicate")
        );
        // A matcher owned by two records names both.
        for (a, b) in [
            ("from = [\"X@n.example\"]", "from = [\"x@n.example\"]"),
            ("list_id = [\"l.example\"]", "list_id = [\"<L.example>\"]"),
            ("feeds = [\"https://f/x\"]", "feeds = [\"https://f/x\"]"),
            ("hosts = [\"www.h.example\"]", "hosts = [\"h.example\"]"),
            ("prefix = [\"https://p/\"]", "prefix = [\" https://p/\"]"),
            ("channel_id = \"UC1\"", "channel_id = \"UC1\""),
        ] {
            let e = parse(&format!(
                "[[publication]]\nname = \"P\"\n{a}\n[[publication]]\nname = \"Q\"\n{b}\n"
            ))
            .unwrap_err();
            assert!(e.contains("\"P\"") && e.contains("\"Q\""), "{e}");
        }
    }

    #[test]
    fn author_only_record_is_valid_and_prefix_beats_author_and_host() {
        let c = parse(
            "[[publication]]\nname = \"ByAuthor\"\nauthor = \"[[Ann]]\"\n[[publication]]\nname = \"ByHost\"\nhosts = [\"s.example\"]\n[[publication]]\nname = \"ByPrefix\"\nauthor = \"Bob\"\nprefix = [\"https://s.example/s/1\"]\n",
        )
        .unwrap();
        let name = |a: &[&str], s: &str| c.by_note(a, s).map(|p| p.name.as_str());
        assert_eq!(name(&["Ann"], "https://other.example/"), Some("ByAuthor"));
        assert_eq!(name(&["Ann"], "https://s.example/s/1/c2"), Some("ByPrefix"));
        assert_eq!(name(&["Ann"], "https://www.s.example/x"), Some("ByHost"));
        // A prefixed record's author is ignored.
        assert_eq!(name(&["Bob"], "https://none.example/"), None);
    }

    #[test]
    fn mail_feed_and_channel_resolvers() {
        let c = parse(
            "[[blog]]\nname = \"B\"\nlink = \"https://b.substack.com/feed\"\n[[newsletter]]\nname = \"N\"\nfrom = [\"@n.example\"]\nlist_id = \"\\\"N\\\" <l.n.example>\"\n[[youtube]]\nchannel = \"Y\"\nid = \"UCy\"\n",
        )
        .unwrap();
        let mail = |f: &str, l: Option<&str>| c.by_mail(f, l, None).map(|p| p.name.as_str());
        assert_eq!(mail("A@N.example", None), Some("N"));
        assert_eq!(mail("x@o.example", Some("l.n.example")), Some("N"));
        assert_eq!(mail("b@substack.com", None), Some("B"));
        assert_eq!(mail("x@o.example", Some("b.substack.com")), Some("B"));
        assert_eq!(mail("x@o.example", None), None);
        assert_eq!(
            c.by_feed(" https://b.substack.com/feed")
                .map(|p| p.name.as_str()),
            Some("B")
        );
        assert_eq!(c.by_channel("UCy").map(|p| p.name.as_str()), Some("Y"));
        assert!(c.fold_notice().is_none());
    }

    /// The third step of `by_mail`: a Substack mail's `List-Post` host against the feed hosts.
    #[test]
    fn by_mail_matches_a_substack_mail_by_its_list_post_host() {
        let c = parse(
            "[[publication]]\nname = \"Own\"\nfeeds = [\"https://www.own.example/feed\", \"https://own.example/notes\"]\n\n[[publication]]\nname = \"Twin A\"\nfeeds = [\"https://twin.example/a\"]\n\n[[publication]]\nname = \"Twin B\"\nfeeds = [\"https://twin.example/b\"]\nhosts = [\"hosted.example\"]\n\n[[publication]]\nname = \"Listed\"\nlist_id = [\"listed.substack.com\"]\n\n[[publication]]\nname = \"Sub\"\nfeeds = [\"https://sub.substack.com/feed\"]\n",
        )
        .unwrap();
        let mail = |list: &str, post: &str| {
            c.by_mail("x@o.example", Some(list), Some(post))
                .map(|p| p.name.as_str())
        };
        let own = "https://own.example/p/a";
        // Two feeds of one record on the host are not ambiguous; `www.` is ignored.
        assert_eq!(mail("new.substack.com", own), Some("Own"));
        assert_eq!(
            mail("new.substack.com", "https://www.own.example/p/a"),
            Some("Own")
        );
        assert_eq!(mail("news.other.example", own), None, "not Substack");
        assert_eq!(mail("listed.substack.com", own), Some("Listed"));
        assert_eq!(mail("sub.substack.com", own), Some("Sub"));
        assert_eq!(
            mail("new.substack.com", "https://twin.example/p/a"),
            None,
            "two records on one host"
        );
        assert_eq!(
            mail("new.substack.com", "https://hosted.example/p/a"),
            None,
            "`hosts` does not count"
        );
    }

    /// A legacy file with no shared publication resolves through the new resolver exactly as
    /// through the per-type rows.
    #[test]
    fn unmerged_legacy_config_resolves_like_the_old_rows() {
        let c = parse(
            "[[blog]]\nname = \"B\"\nshort = \"BB\"\nlink = \"https://b.example/feed\"\n[[newsletter]]\nname = \"N\"\nfrom = [\"@n.example\"]\nhosts = [\"n.example\"]\n[[serial]]\nname = \"S\"\nauthor = \"Ann\"\nkind = \"fanfic\"\n[[serial]]\nname = \"T\"\nprefix = [\"https://t.example/\"]\n[[youtube]]\nchannel = \"Y\"\nid = \"UCy\"\n",
        )
        .unwrap();
        assert_eq!(c.publications().len(), 5);
        assert!(c.fold_notice().is_none());
        assert_eq!(
            c.by_feed(&c.blog[0].link).unwrap().publication(),
            c.blog[0].publication()
        );
        assert_eq!(
            c.by_mail("x@n.example", None, None).unwrap().publication(),
            c.newsletter[0].publication()
        );
        for (s, a, src) in [
            (&c.serial[0], "Ann", "https://z.example/"),
            (&c.serial[1], "Zed", "https://t.example/1"),
        ] {
            assert!(s.matches(&[a], src));
            assert_eq!(c.by_note(&[a], src).unwrap().publication(), s.publication());
        }
        assert_eq!(
            c.by_channel("UCy").unwrap().publication(),
            c.youtube[0].publication()
        );
    }

    /// The typed resolver: prefix, host (with its feed), author, no match.
    #[test]
    fn resolve_is_typed_in_one_order() {
        let c = parse(
            "[[publication]]\nname = \"ByAuthor\"\nauthor = \"Ann\"\n[[publication]]\nname = \"ByPrefix\"\nprefix = [\"https://s.example/s/\"]\n[[publication]]\nname = \"ByHost\"\nfeeds = [\"https://h.example/feed\", \"https://www.k.example/rss\"]\nhosts = [\"s.example\"]\n",
        )
        .unwrap();
        let name = |m: Option<PubMatch<'_>>| m.map(|m| m.publication().name.clone());
        let host = c.resolve(&[], "https://k.example/p/1");
        assert!(matches!(
            host,
            Some(PubMatch::Host {
                feed: Some("https://www.k.example/rss"),
                ..
            })
        ));
        assert_eq!(name(host).as_deref(), Some("ByHost"));
        // Prefix beats the author record listed before it.
        let pre = c.resolve(&["Ann"], "https://s.example/s/1");
        assert!(matches!(pre, Some(PubMatch::Prefix(_))));
        assert_eq!(name(pre).as_deref(), Some("ByPrefix"));
        // Host beats author.
        let src = "https://s.example/other";
        assert_eq!(name(c.resolve(&["Ann"], src)).as_deref(), Some("ByHost"));
        assert!(matches!(
            c.resolve(&["Ann"], "https://other.example/"),
            Some(PubMatch::Author(_))
        ));
        assert_eq!(name(c.resolve(&["Bob"], "https://none.example/")), None);
        // Every match, in order: prefix, host, author.
        let all: Vec<String> = c
            .matches(&["Ann"], "https://s.example/s/1")
            .map(|m| m.publication().name.clone())
            .collect();
        assert_eq!(all, ["ByPrefix", "ByHost", "ByAuthor"]);
        // `by_host`: a `hosts` entry, under the record's first feed.
        assert!(matches!(
            c.by_host("s.example"),
            Some(PubMatch::Host {
                feed: Some("https://h.example/feed"),
                ..
            })
        ));
        assert!(c.by_host("none.example").is_none());
    }

    #[test]
    fn hosts_are_feed_hosts_then_listed_hosts_as_written() {
        let p = Publication {
            feeds: vec![" https://WWW.F.example/feed".into(), "not a url".into()],
            hosts: vec![" www.h.example ".into(), " ".into()],
            ..Publication::default()
        };
        let got: Vec<(String, Option<&str>)> = p.hosts().collect();
        assert_eq!(
            got,
            [
                (
                    "www.f.example".to_owned(),
                    Some(" https://WWW.F.example/feed")
                ),
                ("www.h.example".to_owned(), None),
            ]
        );
    }

    #[test]
    fn legacy_table_names_are_the_non_publication_table_names() {
        use legacy::Table;
        let names = [
            Table::Youtube,
            Table::Blog,
            Table::Newsletter,
            Table::Serial,
        ]
        .map(Table::name);
        assert_eq!(names, LEGACY_TABLE_NAMES);
    }

    #[test]
    fn legacy_tables_keep_their_names_and_answer_intent() {
        use legacy::Table;
        let names: Vec<String> = [
            Table::Publication,
            Table::Blog,
            Table::Newsletter,
            Table::Serial,
            Table::Youtube,
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(
            names,
            ["publication", "blog", "newsletter", "serial", "youtube"]
        );
        let c = parse(
            "[[publication]]\nname = \"P\"\nauthor = \"A\"\n[[newsletter]]\nname = \"N\"\nfrom = [\"@n.example\"]\n[[serial]]\nname = \"N\"\nauthor = \"B\"\n",
        )
        .unwrap();
        assert_eq!(c.origins()[1][0].table.name(), "newsletter");
        assert!(!c.was_serial(0) && !c.was_newsletter(0));
        assert!(c.was_serial(1) && c.was_newsletter(1));
        assert!(!c.was_serial(9));
    }
}
