//! Synthetic newsletter/blog/transcript fixtures (invented text only).
#![allow(clippy::field_reassign_with_default)]

use super::test_support::{enrich, opts};
use super::*;

const BODY: &str = "Welcome to this week's letter about widgets.

Widgets are getting   smaller every year, and the cost keeps falling.
Our analysis shows the median widget shrank by a third.

## Sponsor
This issue is brought to you by Acme Gizmos.
Use code WIDGET for ten percent off.

Manufacturers now ship widgets in bulk to regional hubs.
The hubs reduce shipping time considerably.
Retailers report steady demand through the season.
Some analysts expect a plateau next year.
Others argue demand will keep rising with new uses.
That wraps up the main story.

Subscribe now to get every issue in your inbox.
Share this letter with a friend.
";

const NO_HEADINGS: &str = "Host: Welcome back to the show, today we talk about gardens.
Guest: Thanks for having me, I love gardens.
Host: Let's start with soil.
Guest: Soil is everything, really.
Host: What about water?
Guest: Water less often but deeper.
Host: And pests?
Guest: Pests are a sign of imbalance.
";

fn full() -> EnrichOutput {
    parse(
        r###"Here you go:
```json
{
  "summary": "A letter on shrinking widgets and regional hubs.",
  "entities": [{"name": "Acme Gizmos", "type": "org", "aliases": [], "mentions": 1}],
  "key_claims": [{"claim": "Widgets shrank.", "quote": "the median widget shrank by a third"}],
  "chapters": [{"title": "Intro", "starts_at": "Welcome to this week"}],
  "spans": [{"kind": "sponsor", "first_line": "## Sponsor", "last_line": "Use code WIDGET for ten percent off.", "confidence": 0.99}],
  "content_ends_after": "That wraps up the main story.",
  "scores": {"density": 3}
}
```
Thanks!"###,
    )
    .unwrap()
}

fn note() -> String {
    BODY.to_owned()
}

/// Plan abstract-removal-confidence-deletion WP-2: `full()` still carries the retired `summary`,
/// `entities` and `key_claims` keys; they are accepted, ignored and never counted as malformed.
#[test]
fn parse_strips_fence_and_prose_and_ignores_retired_and_unknown_keys() {
    let o = full();
    assert_eq!(o.spans[0].kind, SpanKind::Sponsor);
    assert_eq!(o.chapters.len(), 1);
    assert_eq!(o.malformed, 0);
    let wrong = parse(r#"{"summary": 7, "entities": "x", "key_claims": 3}"#).unwrap();
    assert_eq!(wrong.malformed, 0);
    assert_eq!(wrong, EnrichOutput::default());
}

#[test]
fn parse_drops_wrong_typed_items_and_counts_them() {
    let o = parse(
        r#"{"content_ends_after": 7,
            "spans": [{"kind": "weird", "first_line": "a", "last_line": "b"}, {"kind": "cta"}],
            "chapters": "nope"}"#,
    )
    .unwrap();
    assert_eq!(o.content_ends_after, None);
    assert_eq!(o.spans.len(), 1);
    assert_eq!(o.spans[0].kind, SpanKind::Other("weird".into()));
    assert_eq!(o.malformed, 1 + 1 + 1);
}

#[test]
fn parse_errors_are_typed() {
    assert_eq!(parse("no json here"), Err(EnrichError::NoObject));
    assert!(matches!(
        parse("{not json}"),
        Err(EnrichError::InvalidJson(_))
    ));
    assert_eq!(parse("[1, {\"a\": 2}]"), Err(EnrichError::NotAnObject));
}

/// Plan round-23 WP-6: the reader mirrors the writer, one span per disjoint folded group.
#[test]
fn removed_spans_mirror_the_writer() {
    let e = enrich(&note(), &full(), &[], opts());
    let spans = removed_spans(&e.text);
    assert_eq!(spans.len(), e.report.spans_folded);
    assert!(spans[0].starts_with("## Sponsor\nThis issue"), "{spans:?}");
    assert!(spans[1].starts_with("Subscribe now"), "{spans:?}");
    assert!(spans[1].ends_with("Share this letter with a friend."));
    // The reader sees the same spans after a re-run (prior folds carried).
    let again = enrich(&e.text, &full(), &[], opts()).text;
    assert_eq!(removed_spans(&again), spans);
}

#[test]
fn removed_spans_hand_written_and_degenerate() {
    let fold = "text\n%% cv-enrich %%\n> [!removed]-\n> one\n> two\n>\n> three\n>\n>\n> four\n\n%% /cv-enrich %%\n";
    assert_eq!(removed_spans(fold), ["one\ntwo", "three", "four"]);
    // The top block (no `[!removed]-` header) and a loose callout are not folds.
    let top = "%% cv-enrich %%\n> [!abstract]-\n> S\n\n%% /cv-enrich %%\n> [!removed]-\n> loose\n";
    assert!(removed_spans(top).is_empty());
    // An unterminated block is ordinary text.
    assert!(removed_spans("%% cv-enrich %%\n> [!removed]-\n> x\n").is_empty());
    assert!(removed_spans("").is_empty());
}

#[test]
fn squeeze_collapses_whitespace() {
    assert_eq!(squeeze("  a \t b\n c  "), "a b c");
}

#[test]
fn full_enrich_renders_headings_and_fold_but_no_top_block() {
    let e = enrich(&note(), &full(), &[], opts());
    let t = &e.text;
    // Plan abstract-removal-confidence-deletion WP-2: no `[!abstract]` block, no ToC, no claims.
    assert!(!t.contains("[!abstract]"), "{t}");
    assert!(!t.contains("[[#"), "{t}");
    assert!(!t.contains("Widgets shrank."), "{t}");
    // Body has a heading (## Sponsor) but it is folded, so chapters apply.
    assert!(
        t.starts_with("%% cv-enrich heading %%\n## Intro\n\nWelcome"),
        "{t}"
    );
    assert!(t.contains("> [!removed]-\n> ## Sponsor\n> This issue"));
    assert!(
        t.contains(">\n> Subscribe now to get every issue in your inbox.\n> Share this letter")
    );
    assert!(t.ends_with("%% /cv-enrich %%\n"));
    assert!(!t[..t.find("[!removed]").unwrap()].contains("Acme Gizmos.\n"));
    assert_eq!(e.report.spans_folded, 2);
    assert_eq!(e.report.lines_folded, 3 + 2);
    assert_eq!(e.report.headings_inserted, 1);
    assert_eq!(e.report.anchors_dropped, 0);
    assert_eq!(e.report.anchors_resolved, 3);
}

#[test]
fn idempotent_rerun_replaces_blocks() {
    let once = enrich(&note(), &full(), &[], opts()).text;
    let twice = enrich(&once, &full(), &[], opts()).text;
    assert_eq!(once, twice);
    assert_eq!(twice.matches("[!abstract]-").count(), 0);
    assert_eq!(twice.matches("[!removed]-").count(), 1);
    assert_eq!(twice.matches("## Intro").count(), 1);
}

#[test]
fn forced_rerun_keeps_prior_fold_and_adds_new() {
    let once = enrich(&note(), &full(), &[], opts()).text;
    let mut o2 = full();
    o2.spans = vec![Span {
        kind: SpanKind::Cta,
        first_line: "Some analysts expect a plateau next year.".into(),
        last_line: "Some analysts expect a plateau next year.".into(),
        confidence: Some(0.9),
    }];
    o2.content_ends_after = None;
    let e = enrich(&once, &o2, &[], opts());
    let fold = &e.text[e.text.find("[!removed]").unwrap()..];
    assert!(fold.contains("> ## Sponsor"));
    assert!(fold.contains("> Subscribe now"));
    assert!(fold.contains(">\n> Some analysts expect a plateau next year.\n\n%% /cv-enrich %%"));
    assert_eq!(e.text.matches("[!removed]-").count(), 1);
    assert_eq!(e.report.lines_folded, 1);
}

#[test]
fn inserted_headings_recognised_on_rerun() {
    let mut o = EnrichOutput::default();
    o.chapters = vec![
        Chapter {
            title: "Soil".into(),
            starts_at: "Host: Let's start".into(),
        },
        Chapter {
            title: "Pests".into(),
            starts_at: "And pests?".into(),
        },
    ];
    let once = enrich(NO_HEADINGS, &o, &[], opts());
    assert_eq!(once.report.headings_inserted, 2);
    assert!(
        once.text.contains("## Pests\n\nHost: And pests?"),
        "contains-fallback"
    );
    let twice = enrich(&once.text, &o, &[], opts());
    assert_eq!(twice.report.headings_inserted, 2);
    assert_eq!(once.text, twice.text);
    assert_eq!(twice.text.matches("## Soil").count(), 1);
}

#[test]
fn existing_headings_mean_chapters_are_ignored() {
    let body = "# Title\n\nIntro text here.\n\n## Part [one]\n\nMore text.\n";
    let mut o = EnrichOutput::default();
    o.chapters = vec![Chapter {
        title: "X".into(),
        starts_at: "More text".into(),
    }];
    let e = enrich(body, &o, &[], opts());
    assert_eq!(e.text, body);
    assert_eq!(e.report.headings_inserted, 0);
    assert_eq!(e.report.anchors_resolved + e.report.anchors_dropped, 0);
}

#[test]
fn headings_in_code_fences_do_not_count() {
    let body = "Intro line.\n```\n# not a heading\n```\nSecond part starts.\nMore.\n";
    let mut o = EnrichOutput::default();
    o.chapters = vec![Chapter {
        title: "Two".into(),
        starts_at: "Second part".into(),
    }];
    let e = enrich(body, &o, &[], opts());
    assert_eq!(e.report.headings_inserted, 1);
}

#[test]
fn unresolved_anchors_dropped_and_counted() {
    let mut o = full();
    o.spans.push(Span {
        kind: SpanKind::Chrome,
        first_line: "This line does not exist".into(),
        last_line: "Nor this one".into(),
        confidence: Some(1.0),
    });
    o.chapters.push(Chapter {
        title: "Ghost".into(),
        starts_at: "Nowhere to be found".into(),
    });
    o.content_ends_after = Some("Missing ending".into());
    let e = enrich(&note(), &o, &[], opts());
    assert_eq!(e.report.anchors_dropped, 3);
    assert!(!e.text.contains("Ghost"));
    assert!(
        e.text
            .contains("Subscribe now to get every issue in your inbox.\nShare")
    );
}

#[test]
fn last_line_must_follow_first_line() {
    let body = "End marker\nalpha\nbeta\ngamma\ndelta\nepsilon\nStart marker\nzeta\n";
    let mut o = EnrichOutput::default();
    o.spans = vec![Span {
        kind: SpanKind::Chrome,
        first_line: "Start marker".into(),
        last_line: "End marker".into(),
        confidence: Some(1.0),
    }];
    let e = enrich(body, &o, &[], opts());
    assert_eq!(e.report.anchors_dropped, 1);
    assert_eq!(e.text, body);
}

#[test]
fn overlapping_spans_merge() {
    let mut o = EnrichOutput::default();
    let sp = |a: &str, b: &str| Span {
        kind: SpanKind::Sponsor,
        first_line: a.into(),
        last_line: b.into(),
        confidence: Some(1.0),
    };
    o.spans = vec![
        sp("## Sponsor", "This issue is brought to you by Acme Gizmos."),
        sp(
            "This issue is brought to you by Acme Gizmos.",
            "Use code WIDGET for ten percent off.",
        ),
    ];
    let e = enrich(BODY, &o, &[], opts());
    assert_eq!(e.report.spans_folded, 1);
    assert_eq!(e.report.lines_folded, 3);
    assert_eq!(e.text.matches("> This issue").count(), 1);
}

#[test]
fn repeated_chrome_resolves_to_successive_occurrences() {
    let body = "Error banner.\nReload page.\nPart one text.\nPart one more.\nPart one end.\nError banner.\nReload page.\nPart two text.\nPart two more.\nPart two end.\n";
    let sp = Span {
        kind: SpanKind::Chrome,
        first_line: "Error banner.".into(),
        last_line: "Reload page.".into(),
        confidence: Some(1.0),
    };
    let mut o = EnrichOutput::default();
    o.spans = vec![sp.clone(), sp];
    let e = enrich(body, &o, &[], opts());
    assert_eq!(e.report.spans_folded, 2);
    assert!(!e.text[..e.text.find("[!removed]").unwrap()].contains("Error banner."));
}

#[test]
fn half_body_cap_refuses_fold_but_keeps_headings() {
    let mut o = full();
    o.spans = vec![Span {
        kind: SpanKind::Chrome,
        first_line: "Welcome to this week's letter about widgets.".into(),
        last_line: "Others argue demand will keep rising with new uses.".into(),
        confidence: Some(1.0),
    }];
    let e = enrich(&note(), &o, &[], opts());
    assert!(e.report.fold_refused_over_half);
    assert_eq!(e.report.lines_folded, 0);
    assert!(!e.text.contains("[!removed]"));
    assert!(!e.text.contains("[!abstract]"));
    // The unfolded `## Sponsor` is an existing heading, so no chapter is inserted.
    assert!(!e.text.contains("## Intro"));
    assert!(e.text.contains("Subscribe now"));
}

#[test]
fn empty_output_leaves_body_unchanged() {
    let n = note();
    let e = enrich(&n, &EnrichOutput::default(), &[], opts());
    assert_eq!(e.text, n);
    assert_eq!(e.report, EnrichReport::default());
}

#[test]
fn span_matching_generated_block_text_is_ignored() {
    let once = enrich(&note(), &full(), &[], opts()).text;
    let mut o = full();
    o.spans = vec![Span {
        kind: SpanKind::Chrome,
        first_line: "> [!removed]-".into(),
        last_line: "%% /cv-enrich %%".into(),
        confidence: Some(1.0),
    }];
    o.content_ends_after = None;
    let e = enrich(&once, &o, &[], opts());
    assert_eq!(e.report.lines_folded, 0);
    assert!(e.report.anchors_dropped >= 1);
    assert_eq!(e.text.matches("[!removed]-").count(), 1);
}

#[test]
fn banners_fold_into_same_callout() {
    let body = "![](https://cdn.example/banner.png)\n\nReal text one.\nReal text two.\nReal text three.\nReal text four.\n\n![[header-art.png]]\n";
    let banners = [
        BannerRef("![](https://cdn.example/banner.png)".into()),
        BannerRef("![[header-art.png]]".into()),
        BannerRef("![[absent.png]]".into()),
    ];
    let e = enrich(body, &EnrichOutput::default(), &banners, opts());
    assert_eq!(e.report.banners_folded, 2);
    assert_eq!(e.text.matches("[!removed]-").count(), 1);
    assert!(e.text.starts_with("Real text one."));
    assert!(
        e.text
            .contains("> ![](https://cdn.example/banner.png)\n>\n> ![[header-art.png]]")
    );
}

#[test]
fn fold_only_mode_skips_headings() {
    let e = enrich(&note(), &full(), &[], EnrichOpts { headings: false });
    assert!(!e.text.contains("[!abstract]"));
    assert!(!e.text.contains("## Intro"));
    assert!(e.text.contains("[!removed]-"));
    assert_eq!(e.report.headings_inserted, 0);
}

/// Every non-blank original line survives in the body or as `> line` in the fold.
fn assert_no_loss(original: &str, out: &str) {
    for l in original.lines().filter(|l| !l.trim().is_empty()) {
        let folded = format!("> {l}");
        assert!(
            out.lines().any(|o| o == l || o == folded),
            "line lost: {l:?}\n--- out:\n{out}"
        );
    }
}

#[test]
fn unterminated_generated_block_keeps_every_line() {
    let once = enrich(&note(), &full(), &[], opts()).text;
    let broken = once.replacen("%% /cv-enrich %%\n", "", 1);
    let e = enrich(&broken, &full(), &[], opts());
    assert_no_loss(&broken, &e.text);
}

#[test]
fn heading_marker_without_heading_keeps_paragraph() {
    let body = "Intro line one.\n%% cv-enrich heading %%\nA real paragraph line.\nMore text.\n";
    let e = enrich(body, &EnrichOutput::default(), &[], opts());
    assert!(e.text.contains("A real paragraph line."));
    assert!(e.text.contains("More text."));
}

#[test]
fn no_line_lost_over_fixtures() {
    let n = note();
    for o in [full(), EnrichOutput::default()] {
        for headings in [true, false] {
            let once = enrich(&n, &o, &[], EnrichOpts { headings }).text;
            assert_no_loss(&n, &once);
            let twice = enrich(&once, &o, &[], EnrichOpts { headings }).text;
            assert_no_loss(&n, &twice);
        }
    }
    let e = enrich(NO_HEADINGS, &full(), &[], opts());
    assert_no_loss(NO_HEADINGS, &e.text);
}

/// A legacy `[!abstract]` top block (as the pre-WP-2 pass wrote it) above an enriched body.
const LEGACY_TOP: &str = "%% cv-enrich %%\n> [!abstract]-\n> A summary.\n>\n> Contents:\n> - [[#Intro]]\n\n%% /cv-enrich %%\n\n";

/// Plan abstract-removal-confidence-deletion WP-2 (a): a re-run on a note carrying a legacy top
/// block drops it, keeps the fold and inserted headings byte-identical, and is idempotent.
#[test]
fn rerun_removes_legacy_top_block_and_keeps_fold() {
    let once = enrich(&note(), &full(), &[], opts()).text;
    let legacy = format!("{LEGACY_TOP}{once}");
    assert!(has_legacy_top(&legacy));
    let e = enrich(&legacy, &full(), &[], opts());
    assert_eq!(e.text, once);
    let empty = enrich(&legacy, &EnrichOutput::default(), &[], opts()).text;
    assert!(!empty.contains("[!abstract]"));
    assert!(empty.contains("> ## Sponsor"));
    assert!(empty.starts_with("Welcome"), "{empty}");
    assert_eq!(strip_top(&legacy).as_deref(), Some(once.as_str()));
    assert_eq!(strip_top(&once), None);
}

/// Audit pin E1: [`strip_top`] removes only a managed `[!abstract]` block outside code fences; a
/// fenced literal managed block and a user-authored `[!abstract]` callout survive byte-identical.
#[test]
fn strip_top_spares_fenced_literal_and_user_callouts() {
    let fenced = format!("Intro.\n\n```\n{LEGACY_TOP}```\n\nText.\n");
    assert!(!has_legacy_top(&fenced));
    assert_eq!(strip_top(&fenced), None);
    let user = "> [!abstract]- My own summary\n> mine\n\nText.\n";
    assert_eq!(strip_top(user), None);
    let fold =
        "%% cv-enrich %%\n%% cv-fold n=1 kind=cta %%\n> [!removed]-\n> Buy.\n\n%% /cv-enrich %%\n";
    let both = format!("{LEGACY_TOP}{fenced}{user}\n{fold}");
    assert_eq!(
        strip_top(&both).as_deref(),
        Some(format!("{fenced}{user}\n{fold}").as_str())
    );
}

/// A close marker right after a `> ` line is a lazy continuation of the callout and renders as
/// text inside it; every close marker follows a blank line instead.
#[test]
fn close_marker_follows_blank_line() {
    let t = enrich(&note(), &full(), &[], opts()).text;
    let lines: Vec<&str> = t.lines().collect();
    let closes: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i] == MARK_CLOSE)
        .collect();
    assert_eq!(closes.len(), 1);
    for i in closes {
        assert_eq!(lines[i - 1], "", "line before close marker {i}");
    }
}

/// Notes enriched before the blank-line fix (close marker glued to the callout) re-run to the
/// fixed layout with the same fold content.
#[test]
fn legacy_glued_close_marker_reruns_to_fixed_layout() {
    let fixed = enrich(&note(), &full(), &[], opts()).text;
    let legacy = fixed.replace(&format!("\n\n{MARK_CLOSE}"), &format!("\n{MARK_CLOSE}"));
    assert_ne!(legacy, fixed);
    assert_eq!(enrich(&legacy, &full(), &[], opts()).text, fixed);
}

/// Plan tn-review-2026-11-04-remediation WP-R2: a ```` fence holding a ``` line stays open (its
/// `#` line is no heading), and a lowercase `## transcript` heading is an existing heading.
#[test]
fn nested_fence_and_lowercase_transcript_heading() {
    let body =
        "Intro line.\n````\n```\n# not a heading\n````\n## transcript\nSecond part starts.\n";
    let mut o = EnrichOutput::default();
    o.chapters = vec![Chapter {
        title: "X".into(),
        starts_at: "Second part".into(),
    }];
    let e = enrich(body, &o, &[], opts());
    assert_eq!(e.text, body);
    assert_eq!(e.report.headings_inserted, 0);
}

/// `strip_structure` removes the top block and inserted headings, keeps the fold and the text,
/// and leaves a body without generated structure byte-identical.
#[test]
fn strip_structure_drops_the_top_block_and_inserted_headings_only() {
    let plain = "First paragraph.\n\n## Own heading\n\nSecond paragraph.\n";
    assert_eq!(strip_structure(plain), plain);
    let fold = "%% cv-enrich %%\n> [!removed]-\n> Buy now.\n%% /cv-enrich %%\n";
    let body = format!(
        "%% cv-enrich %%\n> [!abstract]-\n> Blurb.\n%% /cv-enrich %%\n\nIntro line.\n\n%% cv-enrich heading %%\n## Chapter one\n\nText one.\n\n%% cv-enrich heading %%\n## Chapter two\n\nText two.\n\n{fold}"
    );
    assert_eq!(
        strip_structure(&body),
        format!("Intro line.\n\nText one.\n\nText two.\n\n{fold}")
    );
}

/// `SpanKind::Banner` is stored as `banner`, and a stored `banner` reads back as `Banner`.
#[test]
fn banner_kind_round_trips_as_banner() {
    assert_eq!(SpanKind::Banner.as_str(), "banner");
    assert_eq!(SpanKind::from_str("banner"), SpanKind::Banner);
}

// ---- plan abstract-removal-confidence-deletion WP-3: confidence tiers ----------------------------

const TIER: &str = "Opening paragraph about the river delta and its silt.

Sponsored by Example Boats Ltd.
Visit example boats for spring offers.

The delta grows every year as the river slows down.
Farmers plant along the newest banks each spring.

Follow us on the usual networks.

Fishermen report larger catches near the mouth.
The town council meets about flooding in May.
A new bridge is planned for the north channel.
Tourists come for the birds in autumn.
";

const SPONSOR: (&str, &str) = (
    "Sponsored by Example Boats Ltd.",
    "Visit example boats for spring offers.",
);
const FOLLOW: &str = "Follow us on the usual networks.";

fn ans(spans: &serde_json::Value) -> EnrichOutput {
    parse(&serde_json::json!({ "spans": spans }).to_string()).unwrap()
}

fn span(first: &str, last: &str, conf: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({"kind": "sponsor", "first_line": first, "last_line": last, "confidence": conf})
}

fn tiered(body: &str, o: &EnrichOutput, t: f64) -> EnrichEdit {
    enrich_with(
        body,
        o,
        &[],
        opts(),
        Deletion {
            threshold: t,
            labels: None,
        },
    )
}

/// The body part of an enriched text (before the fold block).
fn body_part(t: &str) -> &str {
    t.split(MARK_OPEN).next().unwrap().trim_end()
}

#[test]
fn spans_at_and_over_the_threshold_are_deleted_under_it_folded() {
    let o = ans(&serde_json::json!([
        span(SPONSOR.0, SPONSOR.1, &serde_json::json!(0.8)),
        span(FOLLOW, FOLLOW, &serde_json::json!(0.79)),
    ]));
    let e = tiered(TIER, &o, 0.8);
    assert!(
        !e.text.contains(SPONSOR.0) && !e.text.contains(SPONSOR.1),
        "{}",
        e.text
    );
    assert!(e.text.contains(&format!("> {FOLLOW}")), "{}", e.text);
    assert_eq!(
        (e.report.lines_deleted, e.report.spans_deleted),
        (2, 1),
        "{:?}",
        e.report
    );
    assert_eq!((e.report.lines_folded, e.report.spans_folded), (1, 1));
    // Over the threshold: both go, and nothing is folded at all.
    let e = tiered(TIER, &o, 0.5);
    assert_eq!((e.report.lines_deleted, e.report.spans_deleted), (3, 2));
    assert!(
        !e.text.contains("[!removed]") && !e.text.contains(FOLLOW),
        "{}",
        e.text
    );
    assert_eq!(e.report.anchors_resolved, 2);
}

#[test]
fn missing_or_malformed_confidence_always_folds() {
    for c in [
        serde_json::json!("high"),
        serde_json::json!(-0.2),
        serde_json::json!(1.5),
        serde_json::Value::Null,
    ] {
        let o = ans(&serde_json::json!([span(FOLLOW, FOLLOW, &c)]));
        assert_eq!(o.spans[0].confidence, None, "{c}");
        let e = tiered(TIER, &o, 0.01);
        assert_eq!(e.report.lines_deleted, 0, "{c}");
        assert!(e.text.contains(&format!("> {FOLLOW}")), "{c}");
    }
    let o = ans(&serde_json::json!([{"kind": "cta", "first_line": FOLLOW, "last_line": FOLLOW}]));
    assert_eq!(o.spans[0].confidence, None);
    assert_eq!(tiered(TIER, &o, 0.01).report.lines_deleted, 0);
}

#[test]
fn overlap_deletes_only_when_every_claim_is_sure_and_footer_banner_fold() {
    // A low-confidence span claims the sponsor's second line: the whole run folds.
    let o = ans(&serde_json::json!([
        span(SPONSOR.0, SPONSOR.1, &serde_json::json!(0.99)),
        span(SPONSOR.1, SPONSOR.1, &serde_json::json!(0.2)),
    ]));
    let e = tiered(TIER, &o, 0.9);
    assert_eq!(e.report.lines_deleted, 0);
    assert!(e.text.contains(&format!("> {}", SPONSOR.0)), "{}", e.text);
    // Both sure: deleted.
    let o = ans(&serde_json::json!([
        span(SPONSOR.0, SPONSOR.1, &serde_json::json!(0.99)),
        span(SPONSOR.1, SPONSOR.1, &serde_json::json!(0.95)),
    ]));
    assert_eq!(tiered(TIER, &o, 0.9).report.lines_deleted, 2);
    // `content_ends_after` (footer) and a banner claim fold even under a sure span.
    let mut o = ans(&serde_json::json!([span(
        "Tourists come for the birds in autumn.",
        "Tourists come for the birds in autumn.",
        &serde_json::json!(0.99)
    )]));
    o.content_ends_after = Some("A new bridge is planned for the north channel.".into());
    let e = tiered(TIER, &o, 0.9);
    assert_eq!(e.report.lines_deleted, 0);
    assert!(e.text.contains("> Tourists come"), "{}", e.text);
    let o = ans(&serde_json::json!([span(
        FOLLOW,
        FOLLOW,
        &serde_json::json!(0.99)
    )]));
    let e = enrich_with(
        TIER,
        &o,
        &[BannerRef(FOLLOW.into())],
        opts(),
        Deletion {
            threshold: 0.9,
            labels: None,
        },
    );
    assert_eq!((e.report.lines_deleted, e.report.banners_folded), (0, 1));
}

#[test]
fn threshold_zero_deletes_nothing_and_equals_enrich() {
    let o = ans(&serde_json::json!([
        span(SPONSOR.0, SPONSOR.1, &serde_json::json!(1.0)),
        span(FOLLOW, FOLLOW, &serde_json::json!(0.99)),
    ]));
    let plain = enrich(TIER, &o, &[], opts());
    let zero = tiered(TIER, &o, 0.0);
    assert_eq!(zero, plain);
    assert_eq!(zero.report.lines_deleted, 0);
    assert!(!deletes(Some(1.0), 0.0) && !deletes(None, 0.5) && deletes(Some(0.5), 0.5));
}

#[test]
fn fenced_and_keep_labelled_lines_are_never_deleted() {
    let header = "Issue of 14 June 2026 — weekly digest";
    let body = format!(
        "Intro text of the post goes here.\n\n```\nSponsored code sample line\n```\n\n{header}\n\nBody one line here.\nBody two line here.\nBody three line here.\nBody four line here.\n"
    );
    let o = ans(&serde_json::json!([
        span(
            "Sponsored code sample line",
            "Sponsored code sample line",
            &serde_json::json!(0.99)
        ),
        span(header, header, &serde_json::json!(0.99)),
    ]));
    // A Keep recorded on another date's header vetoes through the masked key.
    let labels = crate::boilerplate::Labels::from_lines(
        ["Issue of 3 March 2025 — weekly digest"],
        std::iter::empty(),
    );
    let e = enrich_with(
        &body,
        &o,
        &[],
        opts(),
        Deletion {
            threshold: 0.9,
            labels: Some(&labels),
        },
    );
    assert_eq!(e.report.lines_deleted, 0, "{}", e.text);
    assert!(
        e.text.contains("> Sponsored code sample line"),
        "{}",
        e.text
    );
    assert!(e.text.contains(&format!("> {header}")), "{}", e.text);
    // Without the label the header is deleted; the fenced line still folds.
    let e = tiered(&body, &o, 0.9);
    assert_eq!(e.report.lines_deleted, 1, "{}", e.text);
    assert!(!e.text.contains(header), "{}", e.text);
    assert!(
        e.text.contains("> Sponsored code sample line"),
        "{}",
        e.text
    );
}

#[test]
fn half_body_guard_counts_deleted_and_folded_together() {
    let body =
        "Keep one line.\nAd alpha.\nAd beta.\nKeep two line.\nAd gamma.\nAd delta.\nKeep three.\n";
    let o = ans(&serde_json::json!([
        span("Ad alpha.", "Ad beta.", &serde_json::json!(0.99)),
        span("Ad gamma.", "Ad delta.", &serde_json::json!(0.1)),
    ]));
    let e = tiered(body, &o, 0.9);
    assert!(e.report.fold_refused_over_half);
    assert_eq!((e.report.lines_deleted, e.report.lines_folded), (0, 0));
    assert_eq!(e.text, body);
}

/// The review-path equivalent of a deletion: fold at threshold 0, then Delete those groups.
fn delete_groups(text: &str, ids: &[String]) -> String {
    ids.iter().fold(text.to_owned(), |t, id| {
        resolve_groups(&t, &GroupTarget::One(id.clone()), Verdict::Delete)
            .unwrap()
            .text
    })
}

fn keep_all(text: &str) -> String {
    resolve_groups(text, &GroupTarget::All, Verdict::Keep)
        .unwrap()
        .text
}

fn ids_with(text: &str, pick: impl Fn(&FoldGroup) -> bool) -> Vec<String> {
    fold_groups(text)
        .into_iter()
        .filter(|g| pick(g))
        .map(|g| g.id)
        .collect()
}

#[test]
fn repeated_anchor_pairs_keep_their_positions_on_replay() {
    let body = "Lead paragraph of the note here.\n\nAd break.\n\nFirst section text line.\n\nSponsored by Example Boats Ltd.\n\nSecond section text line.\n\nAd break.\n\nThird section text line.\nFourth section text line.\nFifth section text line.\nSixth section text line.\n";
    let o = ans(&serde_json::json!([
        span("Ad break.", "Ad break.", &serde_json::json!(0.3)),
        span(SPONSOR.0, SPONSOR.0, &serde_json::json!(0.99)),
        span("Ad break.", "Ad break.", &serde_json::json!(0.3)),
    ]));
    let del = tiered(body, &o, 0.9);
    assert_eq!(
        (del.report.lines_deleted, del.report.spans_folded),
        (1, 2),
        "{}",
        del.text
    );
    let fold = tiered(body, &o, 0.0);
    // Same body; the two `Ad break.` groups carry the same anchors as when all three fold.
    assert_eq!(body_part(&del.text), body_part(&fold.text));
    let meta = |t: &str| -> Vec<String> {
        t.lines()
            .filter(|l| l.starts_with("%% cv-fold") && l.contains("lines=1 kind=sponsor"))
            .map(str::to_owned)
            .collect()
    };
    let (m_del, m_fold) = (meta(&del.text), meta(&fold.text));
    assert_eq!(m_del.len(), 2);
    assert_eq!(m_del, vec![m_fold[0].clone(), m_fold[2].clone()]);
    // Keep restores each repeated group exactly where the fold-then-Delete review would.
    let sponsor = ids_with(&fold.text, |g| {
        g.lines.iter().any(|l| l.contains("Sponsored"))
    });
    assert_eq!(
        keep_all(&del.text),
        keep_all(&delete_groups(&fold.text, &sponsor))
    );
    // Replay: no change, nothing deleted.
    let again = tiered(&del.text, &o, 0.9);
    assert_eq!(again.text, del.text);
    assert_eq!(again.report.lines_deleted, 0);
}

#[test]
fn prior_fold_group_keeps_position_and_id_after_a_deletion() {
    let first = enrich(
        TIER,
        &ans(&serde_json::json!([span(
            FOLLOW,
            FOLLOW,
            &serde_json::json!(0.5)
        )])),
        &[],
        opts(),
    )
    .text;
    let prior_ids = ids_with(&first, |_| true);
    let o = ans(&serde_json::json!([span(
        SPONSOR.0,
        SPONSOR.1,
        &serde_json::json!(0.99)
    )]));
    let del = tiered(&first, &o, 0.9);
    assert_eq!(del.report.lines_deleted, 2);
    assert_eq!(ids_with(&del.text, |_| true), prior_ids);
    // The prior metadata line is carried byte-identical.
    let prior_meta = first.lines().find(|l| l.starts_with("%% cv-fold")).unwrap();
    assert!(del.text.lines().any(|l| l == prior_meta));
    let fold = tiered(&first, &o, 0.0);
    let sponsor = ids_with(&fold.text, |g| !prior_ids.contains(&g.id));
    let keep = |t: &str| {
        resolve_groups(t, &GroupTarget::One(prior_ids[0].clone()), Verdict::Keep)
            .unwrap()
            .text
    };
    assert_eq!(keep(&del.text), keep(&delete_groups(&fold.text, &sponsor)));
    assert!(keep(&del.text).contains(&format!("\n{FOLLOW}\n")));
}

const FARMERS: &str = "Farmers plant along the newest banks each spring.";

/// `body` enriched once with `FOLLOW` folded (anchored after `FARMERS`), and that group's id.
fn with_prior(body: &str) -> (String, String) {
    let first = enrich(
        body,
        &ans(&serde_json::json!([span(
            FOLLOW,
            FOLLOW,
            &serde_json::json!(0.5)
        )])),
        &[],
        opts(),
    )
    .text;
    assert!(first.contains(&format!("| {FARMERS} %%")), "{first}");
    let id = ids_with(&first, |_| true).remove(0);
    (first, id)
}

fn keep_one(text: &str, id: &str) -> String {
    resolve_groups(text, &GroupTarget::One(id.to_owned()), Verdict::Keep)
        .unwrap()
        .text
}

#[test]
fn a_sure_span_on_a_prior_anchor_line_folds_and_keep_restores_the_prior_group() {
    let (first, id) = with_prior(TIER);
    let o = ans(&serde_json::json!([span(
        FARMERS,
        FARMERS,
        &serde_json::json!(0.99)
    )]));
    let e = tiered(&first, &o, 0.9);
    assert_eq!(e.report.lines_deleted, 0, "{}", e.text);
    assert!(e.text.contains(&format!("> {FARMERS}")), "{}", e.text);
    // Keep the new (anchor-line) group first, then the prior one: it lands at its original place.
    let new = ids_with(&e.text, |g| g.id != id).remove(0);
    let back = keep_one(&keep_one(&e.text, &new), &id);
    assert!(back.contains(&format!("{FARMERS}\n\n{FOLLOW}\n")), "{back}");
}

#[test]
fn a_sure_span_duplicating_a_prior_anchor_text_folds_and_keep_lands_in_place() {
    let body = TIER.replace(
        "Tourists come for the birds in autumn.",
        &format!("Tourists come for the birds in autumn.\n{FARMERS}"),
    );
    let (first, id) = with_prior(&body);
    let o = ans(&serde_json::json!([span(
        FARMERS,
        FARMERS,
        &serde_json::json!(0.99)
    )]));
    let e = tiered(&first, &o, 0.9);
    assert_eq!(e.report.lines_deleted, 0, "{}", e.text);
    let back = keep_one(&e.text, &id);
    assert!(back.contains(&format!("{FARMERS}\n\n{FOLLOW}\n")), "{back}");
}
