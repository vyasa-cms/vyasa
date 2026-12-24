//! `GET /docs/{product}/{slug}/_search?q=` over a bundle's own search index (docs bundles stage 2a, design section 4).
//!
//! Each bundle's index is built from its corpus once, after the unpack and off the request path
//! ([`DocsSearch::ensure`]); a query on a bundle whose index is not built yet starts the build in the background and
//! answers `503` with `Retry-After`. The route answers HTML (a themed page that works without JS, `noindex`) or JSON
//! (`?format=json` or `Accept: application/json`, for the search box). Scope: this version, or every active version
//! of the product with `?all=1`. `q` is at most [`MAX_QUERY_BYTES`]; the route is in the site's `global` rate-limit
//! bucket, as the site search is.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use vyasa_common::AppError;
use vyasa_core::docs_bundles::chrome::escape;
use vyasa_core::docs_bundles::{Cache, ChannelMap};
use vyasa_search::docs::{index_dir, DocsHit, DocsIndex, MAX_QUERY_BYTES};
use vyasa_themes::{PageContext, TemplateType};

use super::docs_bundles::DocsBundles;
use super::page_meta;
use super::routes;
use crate::state::AppState;

/// Results on the HTML page, and the JSON default.
const DEFAULT_LIMIT: usize = 10;
/// The most results one query returns.
const MAX_LIMIT: usize = 25;

/// The search indexes of the unpacked bundles: opened on first use, built once per bundle.
#[derive(Debug)]
pub struct DocsSearch {
    root: PathBuf,
    open: Mutex<HashMap<String, Arc<DocsIndex>>>,
    building: Mutex<HashSet<String>>,
    failed: Mutex<HashSet<String>>,
    /// The bundles the last [`Self::retain`] kept (`None` before the first): a build that ends after a retain
    /// dropped its bundle does not put the index back.
    kept: Mutex<Option<HashSet<String>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Inserts and removes only: a panic while holding the lock leaves the value whole.
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where a bundle's index is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexState {
    /// Built and openable.
    Ready,
    /// Being built now.
    Building,
    /// Not built.
    Missing,
    /// The corpus was refused or is missing (a content error) on this node; it is not retried until the node restarts. A build
    /// that failed for a disk or I/O reason is not remembered: it stays [`Self::Missing`].
    Failed,
}

impl DocsSearch {
    /// Indexes kept below `root` (the docs cache's `.search` folder: hidden, so never taken for a bundle).
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            open: Mutex::new(HashMap::new()),
            building: Mutex::new(HashSet::new()),
            failed: Mutex::new(HashSet::new()),
            kept: Mutex::new(None),
        }
    }

    /// The search folder for a docs cache folder.
    #[must_use]
    pub fn root_of(cache_dir: &Path) -> PathBuf {
        cache_dir.join(".search")
    }

    /// Closes the indexes of bundles not in `keep` (after a channel change) and forgets their failures; their
    /// folders stay on disk, so a rollback to one opens it again.
    pub fn retain(&self, keep: &HashSet<&str>) {
        *lock(&self.kept) = Some(keep.iter().map(|id| (*id).to_owned()).collect());
        lock(&self.open).retain(|id, _| keep.contains(id.as_str()));
        lock(&self.failed).retain(|id| keep.contains(id.as_str()));
    }

    /// Whether `bundle_id`'s index is held open.
    #[cfg(test)]
    #[must_use]
    pub fn is_open(&self, bundle_id: &str) -> bool {
        lock(&self.open).contains_key(bundle_id)
    }

    /// The open index of `bundle_id`, opened from disk on first use; `None` when it is not built.
    #[must_use]
    pub fn get(&self, bundle_id: &str) -> Option<Arc<DocsIndex>> {
        if let Some(i) = lock(&self.open).get(bundle_id) {
            return Some(Arc::clone(i));
        }
        let index = Arc::new(DocsIndex::open(&index_dir(&self.root, bundle_id)).ok()?);
        lock(&self.open).insert(bundle_id.to_owned(), Arc::clone(&index));
        Some(index)
    }

    /// Where the index of `bundle_id` is.
    #[must_use]
    pub fn state(&self, bundle_id: &str) -> IndexState {
        if lock(&self.building).contains(bundle_id) {
            IndexState::Building
        } else if lock(&self.failed).contains(bundle_id) {
            IndexState::Failed
        } else if lock(&self.open).contains_key(bundle_id)
            || index_dir(&self.root, bundle_id).join("meta.json").is_file()
        {
            IndexState::Ready
        } else {
            IndexState::Missing
        }
    }

    /// Builds the index of the unpacked `bundle_id` from its `search/docs.jsonl` unless it is built or being built.
    /// Blocking: call it off the async workers. A corpus whose document count is not the bundle's page count is
    /// refused and its index removed.
    ///
    /// # Errors
    /// Not found when the bundle is not unpacked; the corpus refusal; an internal error when the index cannot be
    /// written.
    pub fn ensure(&self, cache: &Cache, bundle_id: &str) -> Result<(), AppError> {
        if self.state(bundle_id) != IndexState::Missing {
            return Ok(());
        }
        let manifest_pages = cache.index(bundle_id)?.manifest.page_count;
        if !lock(&self.building).insert(bundle_id.to_owned()) {
            return Ok(());
        }
        let dir = index_dir(&self.root, bundle_id);
        let corpus = cache
            .dir()
            .join(bundle_id)
            .join("search")
            .join("docs.jsonl");
        let result = DocsIndex::build(&corpus, &dir).and_then(|index| {
            if index.doc_count() == manifest_pages {
                Ok(index)
            } else {
                drop(index);
                let _ = std::fs::remove_dir_all(&dir);
                Err(AppError::validation(format!(
                    "docs search corpus of {bundle_id} has {} documents for {manifest_pages} pages",
                    index_count(&corpus)
                )))
            }
        });
        if let Ok(index) = &result {
            tracing::info!(
                bundle_id,
                docs = index.doc_count(),
                "docs search index built"
            );
        }
        let result = result.map(|index| {
            // Checked under the `open` lock, which `retain` takes after setting `kept`.
            let mut open = lock(&self.open);
            let held = lock(&self.kept)
                .as_ref()
                .is_none_or(|k| k.contains(bundle_id));
            if held {
                open.insert(bundle_id.to_owned(), Arc::new(index));
            }
        });
        // Only a bundle that is wrong (a corpus line that is not a document, a page count it does not match, no corpus
        // at all) is remembered as failed; a disk or I/O failure stays missing, so the next ensure (a verify retry, a
        // later request) builds again once the node has recovered.
        if let Err(e) = &result {
            let no_corpus = matches!(
                std::fs::metadata(&corpus),
                Err(m) if m.kind() == std::io::ErrorKind::NotFound
            );
            if matches!(e, AppError::Validation { .. }) || no_corpus {
                lock(&self.failed).insert(bundle_id.to_owned());
            }
        }
        lock(&self.building).remove(bundle_id);
        result
    }
}

/// The hits of version `slug` whose target is a path on this site; any other is dropped, as the page chrome drops
/// such links, so a corpus cannot put a `javascript:` or off-site link on the result page or in its JSON.
fn on_site(found: Vec<DocsHit>, slug: &str) -> impl Iterator<Item = Hit> + '_ {
    found
        .into_iter()
        .filter(|hit| vyasa_core::docs_bundles::chrome::site_path(&hit.url).is_some())
        .map(move |hit| Hit {
            version: slug.to_owned(),
            hit,
        })
}

/// The number of non-empty lines of a corpus, for the refusal message.
fn index_count(corpus: &Path) -> usize {
    use std::io::BufRead as _;
    // Line by line: the corpus of a large bundle is tens of MB.
    std::fs::File::open(corpus).map_or(0, |f| {
        std::io::BufReader::new(f)
            .lines()
            .map_while(Result::ok)
            .filter(|l| !l.trim().is_empty())
            .count()
    })
}

/// Builds the index of `bundle_id` in the background, logging a failure.
pub fn build_in_background(docs: &Arc<DocsBundles>, bundle_id: String) {
    if docs.search.state(&bundle_id) != IndexState::Missing {
        return;
    }
    let docs = Arc::clone(docs);
    tokio::task::spawn_blocking(move || {
        if let Err(e) = docs.search.ensure(&docs.cache, &bundle_id) {
            tracing::warn!(bundle_id = %bundle_id, error = %e, "docs search index not built");
        }
    });
}

/// The query of a `_search` request; every field is text so a malformed value never turns the page into a `400`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SearchParams {
    /// The words.
    #[serde(default)]
    pub q: Option<String>,
    /// `json` for the JSON answer.
    #[serde(default)]
    pub format: Option<String>,
    /// `1` or `true`: every active version of the product.
    #[serde(default)]
    pub all: Option<String>,
    /// Results, 1 to 25 (default 10).
    #[serde(default)]
    pub limit: Option<String>,
}

/// Where a search runs.
#[derive(Debug)]
pub struct Searched<'a> {
    /// The product.
    pub product: &'a str,
    /// The channel the search was asked from.
    pub slug: &'a str,
    /// Its bundle.
    pub bundle_id: &'a str,
}

/// One hit with the version it is in.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Hit {
    /// The slug of the version.
    pub(crate) version: String,
    /// The page found.
    #[serde(flatten)]
    pub(crate) hit: DocsHit,
}

fn wants_json(params: &SearchParams, headers: &HeaderMap) -> bool {
    params.format.as_deref() == Some("json")
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.trim_start().starts_with("application/json"))
}

/// Answers a `_search` request.
pub async fn respond(
    state: &AppState,
    docs: &Arc<DocsBundles>,
    map: &Arc<ChannelMap>,
    at: Searched<'_>,
    params: SearchParams,
    headers: &HeaderMap,
) -> Response {
    let json = wants_json(&params, headers);
    let q = params.q.unwrap_or_default();
    let q = q.trim();
    if q.len() > MAX_QUERY_BYTES {
        let message = format!("q is longer than {MAX_QUERY_BYTES} bytes");
        return if json {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": message })),
            )
                .into_response()
        } else {
            (StatusCode::BAD_REQUEST, message).into_response()
        };
    }
    let all = matches!(params.all.as_deref(), Some("1" | "true"));
    let limit = params
        .limit
        .and_then(|l| l.parse::<usize>().ok())
        .map_or(DEFAULT_LIMIT, |l| l.clamp(1, MAX_LIMIT));
    // The versions searched, this one first.
    let mut targets = vec![(at.slug.to_owned(), at.bundle_id.to_owned())];
    if all {
        for c in map.channels(at.product) {
            if let Some(id) = &c.active_bundle {
                if c.slug != at.slug && docs.cache.is_unpacked(id) {
                    targets.push((c.slug.clone(), id.clone()));
                }
            }
        }
    }
    let found = {
        let (docs, q) = (Arc::clone(docs), q.to_owned());
        tokio::task::spawn_blocking(move || run(&docs, &targets, &q, limit)).await
    };
    let hits = match found {
        Ok(Ok(hits)) => hits,
        Ok(Err(NotReady(id))) => {
            // A failed build is not retried until the node restarts: say so, with no `Retry-After` to loop on.
            if docs.search.state(&id) == IndexState::Failed {
                return unavailable(json);
            }
            build_in_background(docs, id);
            return not_ready(json);
        }
        Err(e) => {
            tracing::error!(error = %e, "docs search task failed");
            return crate::public::errors::internal_error();
        }
    };
    if json {
        let commit = docs
            .cache
            .index(at.bundle_id)
            .map(|i| i.manifest.source.commit.clone())
            .unwrap_or_default();
        let body = serde_json::json!({
            "format": "vyasa-docs-search/1",
            "product": at.product,
            "version": at.slug,
            "commit": commit,
            "query": q,
            "results": hits,
        });
        let mut r = Json(body).into_response();
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return r;
    }
    Box::pin(html(state, docs, at, q, all, &hits, headers)).await
}

/// The index of this bundle is not built yet.
struct NotReady(String);

/// Why one version was not searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotSearched {
    /// Its index is not built yet; the caller decides whether to build it.
    NotBuilt,
    /// Its index could not answer.
    Failed,
}

/// Searches the version `slug`, whose bundle is `id`, best first. Reads the disk: call it on a blocking thread.
pub(crate) fn search_version(
    docs: &DocsBundles,
    slug: &str,
    id: &str,
    q: &str,
    limit: usize,
) -> Result<Vec<Hit>, NotSearched> {
    let index = docs.search.get(id).ok_or(NotSearched::NotBuilt)?;
    match index.search(q, limit) {
        Ok(found) => Ok(on_site(found, slug).collect()),
        Err(e) => {
            tracing::warn!(bundle_id = %id, error = %e, "docs search failed");
            Err(NotSearched::Failed)
        }
    }
}

/// Searches `targets` in order and merges by score. A version other than the first whose index is not built is left
/// out (and built); the first must be there.
fn run(
    docs: &Arc<DocsBundles>,
    targets: &[(String, String)],
    q: &str,
    limit: usize,
) -> Result<Vec<Hit>, NotReady> {
    let mut hits = Vec::new();
    for (n, (slug, id)) in targets.iter().enumerate() {
        match search_version(docs, slug, id, q, limit) {
            Ok(found) => hits.extend(found),
            Err(NotSearched::NotBuilt) if n == 0 => return Err(NotReady(id.clone())),
            Err(NotSearched::NotBuilt) => build_in_background(docs, id.clone()),
            Err(NotSearched::Failed) => {}
        }
    }
    hits.sort_by(|a, b| b.hit.score.total_cmp(&a.hit.score));
    hits.truncate(limit);
    Ok(hits)
}

fn not_ready(json: bool) -> Response {
    let message = "The search index of these docs is being built. Try again in a few seconds.";
    let mut r = message_response(json, message);
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
    r
}

fn unavailable(json: bool) -> Response {
    message_response(json, "Search is not available for these docs.")
}

fn message_response(json: bool, message: &'static str) -> Response {
    if json {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, message).into_response()
    }
}

/// The result list: the form (works without JS), then one item per hit.
fn results_html(action: &str, q: &str, all: bool, hits: &[Hit]) -> String {
    let mut out = format!(
        "<form class=\"docs-search\" role=\"search\" action=\"{}\" method=\"get\">\
         <input type=\"search\" name=\"q\" value=\"{}\" maxlength=\"{MAX_QUERY_BYTES}\" aria-label=\"Search the docs\">\
         <label><input type=\"checkbox\" name=\"all\" value=\"1\"{}> All versions</label>\
         <button type=\"submit\">Search</button></form>",
        escape(action),
        escape(q),
        if all { " checked" } else { "" },
    );
    if q.is_empty() {
        return out;
    }
    if hits.is_empty() {
        out.push_str("<p class=\"docs-search-empty\">No pages match.</p>");
        return out;
    }
    out.push_str("<ol class=\"docs-search-results\">");
    for h in hits {
        let _ = write!(
            out,
            "<li><a href=\"{}\">{}</a>{}<p>{}</p></li>",
            escape(&h.hit.url),
            escape(&h.hit.title),
            if all {
                format!(
                    " <span class=\"docs-search-version\">{}</span>",
                    escape(&h.version)
                )
            } else {
                String::new()
            },
            // The generator escapes the body text and adds only `<mark>`.
            h.hit.snippet,
        );
    }
    out.push_str("</ol>");
    out
}

async fn html(
    state: &AppState,
    docs: &Arc<DocsBundles>,
    at: Searched<'_>,
    q: &str,
    all: bool,
    hits: &[Hit],
    headers: &HeaderMap,
) -> Response {
    let Ok(theme) = routes::load_bundle(state).await else {
        return crate::public::errors::internal_error();
    };
    let action = format!("/docs/{}/{}/_search", at.product, at.slug);
    let sidebar = {
        let (cache, id) = (Arc::clone(&docs.cache), at.bundle_id.to_owned());
        tokio::task::spawn_blocking(move || cache.sidebar(&id, "").unwrap_or_default())
            .await
            .unwrap_or_default()
    };
    let title = if q.is_empty() {
        "Search the docs".to_owned()
    } else {
        format!("Search: {q}")
    };
    let origin = crate::feeds::origin_from_headers(headers);
    let site = page_meta::SiteContext::load(state, &origin).await;
    let mut head = page_meta::Head::page(&action, &title, "");
    // A result page is thin content.
    head.indexable = false;
    let ctx = PageContext {
        title: title.clone(),
        post_title: Some(title),
        post_type_slug: Some("docs".to_owned()),
        regions_extra: vec![
            ("content".to_owned(), results_html(&action, q, all, hits)),
            ("docsnav".to_owned(), sidebar),
        ],
        head: head.filtered(state).await.render(&site),
        ..PageContext::default()
    };
    let mut r = match routes::do_render(state, &theme, TemplateType::Page, &ctx, None).await {
        Ok(html) => axum::response::Html(html).into_response(),
        Err(r) => r,
    };
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(version: &str, title: &str, snippet: &str) -> Hit {
        Hit {
            version: version.to_owned(),
            hit: DocsHit {
                path: "p".to_owned(),
                url: "/docs/engine/0-3/p?a=1&b=\"".to_owned(),
                title: title.to_owned(),
                snippet: snippet.to_owned(),
                score: 1.0,
            },
        }
    }

    #[test]
    fn a_result_off_the_site_is_dropped() {
        let at = |url: &str| DocsHit {
            path: "p".to_owned(),
            url: url.to_owned(),
            title: "t".to_owned(),
            snippet: String::new(),
            score: 1.0,
        };
        let kept: Vec<String> = on_site(
            vec![
                at("/docs/engine/0-3/p"),
                at("javascript:alert(1)"),
                at("//evil.example/p"),
                at("/\\evil.example/p"),
                at("https://evil.example/p"),
            ],
            "0-3",
        )
        .map(|h| h.hit.url)
        .collect();
        assert_eq!(kept, ["/docs/engine/0-3/p"]);
    }

    #[test]
    fn the_page_escapes_what_it_did_not_make() {
        let html = results_html(
            "/docs/engine/0-3/_search",
            "<script>",
            true,
            &[hit("0-3", "<b>T</b>", "a <mark>w</mark>")],
        );
        assert!(html.contains("value=\"&lt;script&gt;\""), "{html}");
        assert!(html.contains("&lt;b&gt;T&lt;/b&gt;"), "{html}");
        assert!(html.contains("a=1&amp;b=&quot;"), "{html}");
        assert!(html.contains("<mark>w</mark>"), "{html}");
        assert!(html.contains("docs-search-version\">0-3<"), "{html}");
        assert!(html.contains(" checked"), "{html}");
    }

    #[test]
    fn an_empty_query_shows_the_form_only() {
        let html = results_html("/x", "", false, &[]);
        assert!(html.contains("<form"));
        assert!(!html.contains("No pages match"));
        assert!(results_html("/x", "y", false, &[]).contains("No pages match"));
    }

    #[test]
    fn json_is_asked_by_parameter_or_accept() {
        let mut headers = HeaderMap::new();
        let mut p = SearchParams::default();
        assert!(!wants_json(&p, &headers));
        p.format = Some("json".to_owned());
        assert!(wants_json(&p, &headers));
        p.format = None;
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        assert!(wants_json(&p, &headers));
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html,application/json"),
        );
        assert!(!wants_json(&p, &headers));
    }
}
