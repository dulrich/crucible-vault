//! The daemon's `search` request (plan semsearch-crate WP-4, D22): hybrid search over the one
//! shared `semsearch` handle (Decision 7), so a completed feed write is visible to the next query.
//!
//! **Query embedding (Decision 4).** The target is the `embed` of the first `search_upsert`
//! step ([`crate::steps::search::query_embed_target`]). It is used only when
//! its model id equals the index's recorded space model and the
//! index holds embedded chunks. Otherwise — no `embed`, no recorded space, an empty index, a
//! space mismatch, any embedder failure, or a width mismatch — the query is keyword-only and
//! `semantic` is false; an embedder failure is a `warn` log, never an error.
//!
//! The embed call is async and never holds the index lock; every index call runs on a blocking
//! thread.

use std::path::{Path, PathBuf};

use cv_actions::ConfigSet;
use cv_protocol::{SearchHit, SearchParams, SearchResult};
use cv_providers::ProviderManager;
use cv_search::SearchDb;
use cv_search::semsearch::Query;

/// Upper bound for `limit`.
pub const MAX_LIMIT: u32 = 1000;

/// Runs one `search` request. Errors are index open/SQL failures only.
pub async fn search(
    db: &SearchDb,
    config: &ConfigSet,
    mgr: &ProviderManager,
    params: &SearchParams,
) -> Result<SearchResult, String> {
    let text = params.query.trim().to_owned();
    if text.is_empty() {
        return Ok(SearchResult {
            hits: Vec::new(),
            semantic: false,
            offline: false,
        });
    }
    let limit = params.limit.clamp(1, MAX_LIMIT) as usize;
    // The first call opens the index (blocking); keep it off the tokio workers.
    let db = db.clone();
    let (shared, space) = tokio::task::spawn_blocking(move || {
        let shared = db.shared().map_err(|e| e.to_string())?;
        let space = {
            let idx = cv_search::index::lock(&shared);
            idx.space().cloned().filter(|_| idx.embedded_count() > 0)
        };
        Ok::<_, String>((shared, space))
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut vector = None;
    if let (Some(space), Some(t)) = (space, crate::steps::search::query_embed_target(config))
        && t.model == space.model
    {
        match mgr
            .embed(&t.provider, &t.model, std::slice::from_ref(&text))
            .await
        {
            Ok(out) => match out.vectors.into_iter().next() {
                Some(v) if v.len() == space.dim => vector = Some(v),
                other => tracing::warn!(
                    width = other.map(|v| v.len()),
                    dim = space.dim,
                    "search: query embedding width mismatch; keyword-only"
                ),
            },
            Err(e) => {
                tracing::warn!(provider = %t.provider.id, error = %e, "search: embedder failed; keyword-only");
            }
        }
    }

    let semantic = vector.is_some();
    let hits = tokio::task::spawn_blocking(move || {
        let mut q = Query::new(&text).with_limit(limit);
        if let Some(v) = vector {
            q = q.with_vector(v);
        }
        cv_search::index::lock(&shared).search(&q)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(SearchResult {
        hits: hits
            .into_iter()
            .map(|h| SearchHit {
                path: h.source,
                title: h.title,
                heading: h.heading,
                snippet: h.snippet,
                score: h.score,
            })
            .collect(),
        semantic,
        offline: false,
    })
}

/// A replica's answer while its hub cannot search: the full-text table of the local index at base
/// path `index_db`. The table keeps no text, so `heading` and `snippet` are empty.
pub async fn search_offline(
    index_db: PathBuf,
    params: SearchParams,
) -> Result<SearchResult, String> {
    let hits = tokio::task::spawn_blocking(move || {
        let Some(terms) = fts_terms(&params.query) else {
            return Ok(Vec::new());
        };
        let limit = params.limit.clamp(1, MAX_LIMIT) as usize;
        let reader = cv_index::Reader::open_current(&index_db)?;
        let q = reader.query();
        q.fts(&terms, limit)?
            .into_iter()
            // The index leaves dot folders out; a trashed note must not come back through it.
            .filter(|h| !h.path.starts_with(".trash/"))
            .map(|h| {
                Ok(SearchHit {
                    title: title(&q, &h.path)?,
                    path: h.path,
                    heading: String::new(),
                    snippet: String::new(),
                    score: -h.rank,
                })
            })
            .collect::<cv_index::Result<Vec<_>>>()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(SearchResult {
        hits,
        semantic: false,
        offline: true,
    })
}

/// `text` as an FTS5 query that needs every word, none of it read as FTS5 syntax: each word is a
/// quoted string. `None` without a word. NUL separates too: FTS5 would end the query there, inside
/// a quote.
fn fts_terms(text: &str) -> Option<String> {
    let terms: Vec<String> = text
        .split(|c: char| c.is_whitespace() || c == '\0')
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// The title the hub's hits carry: the `title` property when it is a non-blank string, else the
/// file stem.
fn title(q: &cv_index::Query<'_>, path: &str) -> cv_index::Result<String> {
    let own = q
        .props(path)?
        .into_iter()
        .filter(|p| p.key == "title")
        .find_map(|p| match p.value {
            serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            _ => None,
        });
    Ok(own.unwrap_or_else(|| {
        Path::new(path)
            .file_stem()
            .map_or_else(|| path.to_owned(), |s| s.to_string_lossy().into_owned())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Vault {
        dir: tempfile::TempDir,
        rt: tokio::runtime::Runtime,
    }

    impl Vault {
        fn new(notes: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("vault");
            for (path, text) in notes {
                let p = root.join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            }
            drop(cv_index::Index::create(&root, &dir.path().join("index.db")).unwrap());
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            Self { dir, rt }
        }

        fn ask(&self, query: &str, limit: u32) -> SearchResult {
            let r = self.rt.block_on(search_offline(
                self.dir.path().join("index.db"),
                SearchParams {
                    query: query.into(),
                    limit,
                },
            ));
            let r = r.unwrap_or_else(|e| panic!("{:?}: {e}", query.get(..40)));
            assert!(r.offline && !r.semantic);
            r
        }

        fn paths(&self, query: &str) -> Vec<String> {
            self.ask(query, 10)
                .hits
                .into_iter()
                .map(|h| h.path)
                .collect()
        }
    }

    #[test]
    fn fts_terms_quotes_every_word() {
        assert_eq!(fts_terms(""), None);
        assert_eq!(fts_terms(" \t\n\0 "), None);
        assert_eq!(fts_terms("  a  b ").as_deref(), Some(r#""a" "b""#));
        assert_eq!(fts_terms(r#"a"b AND"#).as_deref(), Some(r#""a""b" "AND""#));
        assert_eq!(fts_terms("a\0b").as_deref(), Some(r#""a" "b""#));
    }

    #[test]
    fn offline_search_needs_every_word_and_reads_no_syntax() {
        let v = Vault::new(&[
            (
                "n/zebra.md",
                "---\ntitle: The Zebra\n---\nzebra stripes and naïve 東京 text\n",
            ),
            ("n/plain.md", "zebra zebra zebra only\n"),
            (".trash/gone.md", "zebra stripes discarded\n"),
        ]);
        assert_eq!(v.paths("zebra stripes"), ["n/zebra.md"]);
        assert_eq!(v.paths("ZEBRA").len(), 2, "the trashed note is not found");
        assert!(v.paths("discarded").is_empty());
        assert!(v.paths("zebra absent").is_empty());
        let hits = v.ask("zebra", 10).hits;
        assert!(
            hits[0].score >= hits[1].score && hits[1].score > 0.0,
            "{hits:?}"
        );
        for h in &hits {
            let title = if h.path == "n/zebra.md" {
                "The Zebra"
            } else {
                "plain"
            };
            assert_eq!(
                (h.title.as_str(), h.heading.as_str(), h.snippet.as_str()),
                (title, "", "")
            );
        }
        assert_eq!(v.ask("zebra", 0).hits.len(), 1, "the limit is at least 1");
        assert_eq!(v.ask("zebra", u32::MAX).hits.len(), 2);

        // A word of punctuation alone finds nothing and hides nothing.
        for p in [
            "-", "\"", "(", ")", "*", ":", "^", "+", "{}", "\"\"", "'", "\\", "%",
        ] {
            assert!(v.paths(p).is_empty(), "{p}");
            for q in [
                format!("{p} stripes"),
                format!("stripes {p}"),
                format!("zebra {p} stripes"),
            ] {
                assert_eq!(v.paths(&q), ["n/zebra.md"], "{q}");
            }
        }
        for blank in ["", "   ", "\t\n", "\0", "\u{a0}"] {
            assert!(v.paths(blank).is_empty(), "{blank:?}");
        }
        // Operators, columns and prefixes are words like any other.
        assert_eq!(
            v.paths("stripes AND zebra"),
            ["n/zebra.md"],
            "`and` is in the text"
        );
        for q in [
            "stripes OR zebra",
            "stripes NOT zebra",
            "body:stripes",
            "NEAR(zebra stripes)",
        ] {
            assert!(v.paths(q).is_empty(), "{q}");
        }
        for q in [
            "stripes*",
            "(stripes)",
            "\"stripes\"",
            "^stripes",
            "-stripes",
            "東京",
            "naïve",
        ] {
            assert_eq!(v.paths(q), ["n/zebra.md"], "{q}");
        }
        assert_eq!(v.paths("zebra\0stripes"), ["n/zebra.md"]);
        assert_eq!(v.paths(&"zebra ".repeat(2000)).len(), 2);
        assert_eq!(v.paths(&format!("{}zebra", "- ".repeat(2000))).len(), 2);
        assert!(
            v.paths(&(0..2000).map(|i| format!("w{i} ")).collect::<String>())
                .is_empty()
        );
    }
}
