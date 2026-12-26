//! The search index of one docs bundle (docs bundles stage 2a), built from its corpus `search/docs.jsonl`.
//!
//! A bundle ships documents, not an index (see `docs/DOCS-BUNDLES.md`), so the node builds the index once, after the
//! unpack, into a folder of its own, and opens it read-only (Tantivy's mmap directory) for queries. The folder name
//! carries [`SCHEMA`]: a Vyasa with another schema finds no folder and builds a new one from the same corpus, off the
//! request path. A build writes into a temporary folder and renames it into place, so a half-built index is never
//! opened.

use std::io::BufRead as _;
use std::path::{Path, PathBuf};

use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{Field, OwnedValue, Schema, STORED, STRING, TEXT};
use tantivy::snippet::SnippetGenerator;
use tantivy::{Index, IndexReader, ReloadPolicy, TantivyDocument};
use vyasa_common::AppError;

use crate::query::{escape_query, highlight_as_mark};

/// The index schema's version, part of the folder name.
pub const SCHEMA: u32 = 2;

/// The longest query, in bytes; a longer one is refused by the routes.
pub const MAX_QUERY_BYTES: usize = 256;

/// Builds started by this process, so two builds never share a temporary folder.
static BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writer memory for one build. A 30,000-page corpus indexes in a few seconds with this.
const WRITER_BYTES: usize = 50_000_000;

/// The folder `cache/<schema>/<bundle_id>` holding a bundle's index, below a search root such as
/// `<docs cache>/.search`.
#[must_use]
pub fn index_dir(root: &Path, bundle_id: &str) -> PathBuf {
    root.join(format!("v{SCHEMA}")).join(bundle_id)
}

/// One line of `search/docs.jsonl`.
#[derive(Debug, serde::Deserialize)]
struct CorpusDoc {
    id: String,
    url: String,
    title: String,
    #[serde(default)]
    headings: Vec<String>,
    #[serde(default)]
    body: String,
}

/// One hit.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DocsHit {
    /// The page's path below the version root.
    pub path: String,
    /// The page's address on the site.
    pub url: String,
    /// The page title.
    pub title: String,
    /// Body text around the match, HTML-escaped, with `<mark>` around the matched words.
    pub snippet: String,
    /// Tantivy's score.
    pub score: f32,
}

#[derive(Clone, Copy)]
struct Fields {
    path: Field,
    url: Field,
    title: Field,
    headings: Field,
    body: Field,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let fields = Fields {
        path: b.add_text_field("path", STRING | STORED),
        url: b.add_text_field("url", STORED),
        title: b.add_text_field("title", TEXT | STORED),
        headings: b.add_text_field("headings", TEXT),
        // Stored: the snippet generator reads the stored text.
        body: b.add_text_field("body", TEXT | STORED),
    };
    (b.build(), fields)
}

fn internal(what: &str, e: impl std::fmt::Display) -> AppError {
    AppError::internal_msg(format!("docs search: {what}: {e}"))
}

/// A bundle's index, open read-only.
pub struct DocsIndex {
    index: Index,
    reader: IndexReader,
    fields: Fields,
}

impl std::fmt::Debug for DocsIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocsIndex")
            .field("docs", &self.doc_count())
            .finish_non_exhaustive()
    }
}

impl DocsIndex {
    /// Builds the index of `corpus` (a `search/docs.jsonl`) into `dir`, which must not exist, and opens it. Only the
    /// documents whose path and URL `listed` accepts go in. Returns the index and the number of documents in the corpus,
    /// those left out included.
    ///
    /// # Errors
    /// A validation error for a corpus line that is not a document; an internal error when the folder cannot be
    /// written; any error of `listed`. Nothing is left at `dir` on error.
    pub fn build(
        corpus: &Path,
        dir: &Path,
        listed: &dyn Fn(&str, &str) -> Result<bool, AppError>,
    ) -> Result<(Self, u64), AppError> {
        let parent = dir
            .parent()
            .ok_or_else(|| internal("index folder", dir.display()))?;
        std::fs::create_dir_all(parent).map_err(|e| internal("create", e))?;
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| internal("index folder", dir.display()))?;
        let n = BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = parent.join(format!(".build-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| internal("create", e))?;
        let documents = match write_index(corpus, &tmp, listed) {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(e);
            }
        };
        if let Err(e) = std::fs::rename(&tmp, dir) {
            let _ = std::fs::remove_dir_all(&tmp);
            // Another build of the same bundle won the race: its index is as good as ours.
            if !dir.is_dir() {
                return Err(internal("rename", e));
            }
        }
        Ok((Self::open(dir)?, documents))
    }

    /// Opens the index at `dir` read-only.
    ///
    /// # Errors
    /// Not found when there is no index there; internal when it cannot be read or has another schema.
    pub fn open(dir: &Path) -> Result<Self, AppError> {
        if !dir.join("meta.json").is_file() {
            return Err(AppError::NotFound {
                resource: "docs search index",
                ident: dir.display().to_string(),
            });
        }
        let index = Index::open_in_dir(dir).map_err(|e| internal("open", e))?;
        let (want, fields) = schema();
        if index.schema() != want {
            return Err(internal("open", "the index has another schema"));
        }
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(|e| internal("reader", e))?;
        Ok(Self {
            index,
            reader,
            fields,
        })
    }

    /// The number of documents.
    #[must_use]
    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// The best `limit` pages for `q`: title matches weigh most, then headings, then the body. An empty query finds
    /// nothing; query syntax is taken as plain words.
    ///
    /// # Errors
    /// Internal when the search fails.
    pub fn search(&self, q: &str, limit: usize) -> Result<Vec<DocsHit>, AppError> {
        let words = escape_query(q);
        if words.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let f = self.fields;
        let mut parser = QueryParser::for_index(&self.index, vec![f.title, f.headings, f.body]);
        parser.set_field_boost(f.title, 3.0);
        parser.set_field_boost(f.headings, 2.0);
        let (query, _) = parser.parse_query_lenient(&words);
        let searcher = self.reader.searcher();
        let top = searcher
            .search(&query, &TopDocs::with_limit(limit).order_by_score())
            .map_err(|e| internal("query", e))?;
        let snippets = SnippetGenerator::create(&searcher, &*query, f.body).ok();
        let mut hits = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let doc: TantivyDocument = searcher.doc(addr).map_err(|e| internal("read", e))?;
            let text = |field| match doc.get_first(field).map(OwnedValue::from) {
                Some(OwnedValue::Str(s)) => s,
                _ => String::new(),
            };
            let snippet = match &snippets {
                Some(g) => highlight_as_mark(&g.snippet_from_doc(&doc).to_html()),
                None => String::new(),
            };
            hits.push(DocsHit {
                path: text(f.path),
                url: text(f.url),
                title: text(f.title),
                snippet,
                score,
            });
        }
        Ok(hits)
    }
}

/// Writes the listed documents of `corpus` into `dir` and returns how many documents the corpus has.
fn write_index(
    corpus: &Path,
    dir: &Path,
    listed: &dyn Fn(&str, &str) -> Result<bool, AppError>,
) -> Result<u64, AppError> {
    let mut documents = 0;
    let (schema, f) = schema();
    let index = Index::create_in_dir(dir, schema).map_err(|e| internal("create", e))?;
    let mut writer = index
        .writer::<TantivyDocument>(WRITER_BYTES)
        .map_err(|e| internal("writer", e))?;
    let file = std::fs::File::open(corpus).map_err(|e| internal("corpus", e))?;
    for (n, line) in std::io::BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|e| internal("corpus", e))?;
        if line.trim().is_empty() {
            continue;
        }
        let d: CorpusDoc = serde_json::from_str(&line)
            .map_err(|e| AppError::validation(format!("docs search corpus line {}: {e}", n + 1)))?;
        documents += 1;
        if !listed(&d.id, &d.url)? {
            continue;
        }
        let mut doc = TantivyDocument::default();
        doc.add_text(f.path, &d.id);
        doc.add_text(f.url, &d.url);
        doc.add_text(f.title, &d.title);
        for h in &d.headings {
            doc.add_text(f.headings, h);
        }
        doc.add_text(f.body, &d.body);
        writer.add_document(doc).map_err(|e| internal("add", e))?;
    }
    writer.commit().map_err(|e| internal("commit", e))?;
    writer
        .wait_merging_threads()
        .map_err(|e| internal("merge", e))?;
    Ok(documents)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus(dir: &Path, lines: &[serde_json::Value]) -> PathBuf {
        let path = dir.join("docs.jsonl");
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        std::fs::write(&path, text).expect("write corpus");
        path
    }

    #[allow(clippy::unnecessary_wraps)] // the shape `build` asks for
    fn all(_path: &str, _url: &str) -> Result<bool, AppError> {
        Ok(true)
    }

    fn sample(dir: &Path) -> PathBuf {
        corpus(
            dir,
            &[
                serde_json::json!({"id": "", "url": "/docs/engine/0-3", "title": "Overview", "headings": [], "body": "An engine for batch and streaming."}),
                serde_json::json!({"id": "guides/install", "url": "/docs/engine/0-3/guides/install", "title": "Install", "headings": ["From PyPI"], "body": "Install the wheel with pip. Then start a session."}),
                serde_json::json!({"id": "guides/joins", "url": "/docs/engine/0-3/guides/joins", "title": "Joins", "headings": ["Install-free joins"], "body": "A hash join builds a table <b>in memory</b>."}),
            ],
        )
    }

    #[test]
    fn builds_opens_and_ranks_the_title_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = index_dir(&tmp.path().join(".search"), &"a".repeat(64));
        let (built, documents) = DocsIndex::build(&sample(tmp.path()), &dir, &all).expect("build");
        assert_eq!((built.doc_count(), documents), (3, 3));
        drop(built);
        let index = DocsIndex::open(&dir).expect("open");
        let hits = index.search("install", 10).expect("search");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].path, "guides/install");
        assert_eq!(hits[0].url, "/docs/engine/0-3/guides/install");
        assert!(
            hits[0].snippet.contains("<mark>Install</mark>"),
            "{:?}",
            hits[0].snippet
        );
        assert_eq!(hits[1].path, "guides/joins", "a heading match counts");
        // No temporary folder is left beside it.
        let left: Vec<_> = std::fs::read_dir(dir.parent().expect("parent"))
            .expect("list")
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn body_html_is_escaped_in_snippets_and_syntax_is_plain_words() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("ix");
        let (index, _) = DocsIndex::build(&sample(tmp.path()), &dir, &all).expect("build");
        let hits = index.search("memory", 10).expect("search");
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("&lt;b&gt;"),
            "{:?}",
            hits[0].snippet
        );
        for hostile in ["title:(", "\"unclosed", "a AND OR", "*", "~~~", ""] {
            index.search(hostile, 10).expect("no parse error");
        }
        assert!(index.search("", 10).expect("empty").is_empty());
        assert!(index.search("install", 0).expect("zero").is_empty());
    }

    #[test]
    fn a_bad_corpus_leaves_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("bad.jsonl");
        std::fs::write(&path, "{\"id\": \"x\"}\n").expect("write");
        let dir = tmp.path().join("root").join("ix");
        let err = DocsIndex::build(&path, &dir, &all).expect_err("refused");
        assert!(err.to_string().contains("line 1"), "{err}");
        assert!(!dir.exists());
        assert_eq!(
            std::fs::read_dir(tmp.path().join("root"))
                .expect("list")
                .count(),
            0
        );
        assert!(matches!(
            DocsIndex::open(&dir),
            Err(AppError::NotFound { .. })
        ));
    }

    #[test]
    fn a_document_that_is_not_listed_is_counted_but_not_found() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let corpus = sample(tmp.path());
        let (index, documents) = DocsIndex::build(&corpus, &tmp.path().join("ix"), &|path, url| {
            assert!(url.ends_with(path), "{url} is the URL of {path}");
            Ok(path != "guides/install")
        })
        .expect("build");
        assert_eq!((index.doc_count(), documents), (2, 3));
        let hits = index.search("install", 10).expect("search");
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["guides/joins"]);

        // A page that could not be checked fails the build instead of being left out for good.
        let dir = tmp.path().join("failed");
        let err = DocsIndex::build(&corpus, &dir, &|_, _| Err(internal("page", "disk")))
            .expect_err("the error is passed on");
        assert!(!matches!(err, AppError::Validation { .. }), "{err}");
        assert!(!dir.exists());
    }

    #[test]
    fn a_document_refused_for_its_url_takes_no_place_under_the_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let document = |id: &str, url: &str, title: &str| serde_json::json!({"id": id, "url": url, "title": title, "headings": [], "body": "How to install it."});
        let corpus = corpus(
            tmp.path(),
            &[
                document("away", "https://elsewhere.example/install", "Install"),
                document("here", "/docs/engine/0-3/here", "Here"),
            ],
        );
        let first = |name: &str, listed: &dyn Fn(&str, &str) -> Result<bool, AppError>| {
            let (index, _) =
                DocsIndex::build(&corpus, &tmp.path().join(name), listed).expect("build");
            let hits = index.search("install", 1).expect("search");
            hits.into_iter().map(|h| h.path).collect::<Vec<_>>()
        };
        assert_eq!(first("all", &all), ["away"], "it ranks first");
        assert_eq!(first("ix", &|_, url| Ok(url.starts_with('/'))), ["here"]);
    }

    #[test]
    fn a_second_build_of_the_same_bundle_keeps_the_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("ix");
        let corpus = sample(tmp.path());
        DocsIndex::build(&corpus, &dir, &all).expect("first");
        let (again, _) = DocsIndex::build(&corpus, &dir, &all).expect("second");
        assert_eq!(again.doc_count(), 3);
    }
}
