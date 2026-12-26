//! The post-activation probe of a docs channel (docs bundles stage 2b; design section 5, step 5).
//!
//! Right after an activation through the API, the channel's live addresses are asked on this node the way a visitor
//! asks them: its version root, up to [`SAMPLED_PAGES`] other pages of the bundle (evenly spaced over its sorted page
//! list, so a rerun asks the same ones) and one search for the first word of the pages it lists
//! ([`crate::docs_verify::probe_word`]). Each address must be routed to the bundle just activated (not handed off, not
//! cold, not another bundle) and its handler must answer `200` (a page's body is not read); the search must answer
//! a search result, with at least one hit unless the bundle offers the search nothing. A failure switches the channel back to the bundle it
//! served before ([`crate::docs_activate::activate`] does that), counts `vyasa_docs_probe_failures_total` (the
//! `VyasaDocsProbeFailed` alert) and logs at error level.
//!
//! The probe covers the node that took the activation; another node reads the same channels and reports what it
//! serves at `GET /api/v1/docs/status`, which the docs monitor watches.

use std::future::Future;
use std::sync::Arc;

use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use vyasa_common::AppError;

use crate::public::docs_bundles::{self, Address, Decision, DocsBundles};
use crate::public::docs_search::SearchParams;
use crate::public::routes::EntryParams;
use crate::state::AppState;

/// Pages asked besides the version root.
pub const SAMPLED_PAGES: usize = 20;

/// The problems kept in a report.
const MAX_PROBLEMS: usize = 10;

/// The largest search answer read from a handler (a page's body is never read: the probe judges a page by its status,
/// so a page of any size the bundle may hold passes when it serves).
const MAX_SEARCH_BODY: usize = 16 * 1024 * 1024;

/// One live address: a page below the version root (empty for the root), or the version's search for `search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// A page.
    Page(String),
    /// `_search?q=<word>&format=json`.
    Search(String),
}

/// What the probe found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// Pages asked, the root included.
    pub pages: usize,
    /// Whether the search answered with a hit (without one when the bundle offers it nothing).
    pub search: bool,
    /// The first problems found; empty when the channel serves the bundle.
    pub problems: Vec<String>,
}

impl Probe {
    fn problem(&mut self, message: String) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(message);
        }
    }

    /// Whether nothing was found.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.problems.is_empty()
    }
}

/// The pages asked of a bundle whose sorted page paths are `paths`: the root, then up to [`SAMPLED_PAGES`] others
/// evenly spaced.
#[must_use]
pub fn sample(paths: &[&str]) -> Vec<String> {
    let others: Vec<&str> = paths.iter().copied().filter(|p| !p.is_empty()).collect();
    let mut out = vec![String::new()];
    if others.len() <= SAMPLED_PAGES {
        out.extend(others.iter().map(|p| (*p).to_owned()));
    } else {
        out.extend((0..SAMPLED_PAGES).map(|i| others[i * others.len() / SAMPLED_PAGES].to_owned()));
    }
    out
}

/// Probes `product/slug`, which should serve `bundle_id`; `get` answers one live address with its status and body.
///
/// # Errors
/// The disk error that kept the probe from starting (the bundle's index or search corpus cannot be read); an address
/// that answers wrongly or cannot be read is a problem in the report, not an error.
pub async fn probe<G, F>(
    docs: &Arc<DocsBundles>,
    product: &str,
    slug: &str,
    bundle_id: &str,
    get: G,
) -> Result<Probe, AppError>
where
    G: Fn(Ask) -> F,
    F: Future<Output = (StatusCode, Vec<u8>)>,
{
    let index = docs.cache.index(bundle_id)?;
    let mut paths: Vec<&str> = index.pages().collect();
    paths.sort_unstable();
    let pages = sample(&paths);
    let word = {
        let (docs, id) = (Arc::clone(docs), bundle_id.to_owned());
        tokio::task::spawn_blocking(move || {
            // The index is built here when this node has not built it yet, so the search below finds it ready.
            docs.search.ensure(&docs.cache, &id)?;
            wait_while_building(&docs, &id, SEARCH_BUILD_WAIT)?;
            crate::docs_verify::probe_word(&docs, &id)
        })
        .await
        .map_err(|e| AppError::internal_msg(format!("docs probe task failed: {e}")))??
    };
    let mut out = Probe::default();
    for path in pages {
        out.pages += 1;
        let shown = format!("/docs/{product}/{slug}{}", at(&path));
        match routed(docs, product, slug, &path).await {
            Ok(Some(id)) if id == bundle_id => {}
            Ok(Some(id)) => out.problem(format!("{shown} is served from bundle {id}")),
            Ok(None) => {
                out.problem(format!("{shown} is not served from a bundle"));
                continue;
            }
            Err(e) => {
                out.problem(format!("{shown} could not be read: {e}"));
                continue;
            }
        }
        let (status, _) = get(Ask::Page(path)).await;
        if status != StatusCode::OK {
            out.problem(format!("{shown} answered {}", status.as_u16()));
        }
    }
    // A bundle that offers the search nothing (every page `noindex`, say) must still answer a search result.
    let must_find = word.is_some();
    let word = word.unwrap_or_else(|| "docs".to_owned());
    let shown = format!("/docs/{product}/{slug}/_search?q={word}");
    match routed(docs, product, slug, "_search").await {
        Ok(Some(id)) if id == bundle_id => {
            let (status, body) = get(Ask::Search(word)).await;
            if status == StatusCode::OK {
                match search_problem(&body, must_find) {
                    Some(problem) => out.problem(format!("{shown} {problem}")),
                    None => out.search = true,
                }
            } else {
                out.problem(format!("{shown} answered {}", status.as_u16()));
            }
        }
        Ok(Some(id)) => out.problem(format!("{shown} is served from bundle {id}")),
        Ok(None) => out.problem(format!("{shown} is not served from a bundle")),
        Err(e) => out.problem(format!("{shown} could not be read: {e}")),
    }
    Ok(out)
}

/// How long the probe waits for a search index another request is building (a visitor's search can start the build
/// on this node between the switch and the probe).
const SEARCH_BUILD_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Blocks while another task builds the search index of `bundle_id`, up to `wait`.
///
/// # Errors
/// Internal when the build is still running after `wait`, or ended without an index (a failed build is told apart
/// from a ready one; the search probe then reports it).
fn wait_while_building(
    docs: &DocsBundles,
    bundle_id: &str,
    wait: std::time::Duration,
) -> Result<(), AppError> {
    use crate::public::docs_search::IndexState;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match docs.search.state(bundle_id) {
            IndexState::Building if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            IndexState::Building => {
                return Err(AppError::internal_msg(format!(
                    "the search index of {bundle_id} was still being built after {} s",
                    wait.as_secs()
                )));
            }
            IndexState::Ready => return Ok(()),
            IndexState::Failed | IndexState::Missing => {
                return Err(AppError::internal_msg(format!(
                    "the search index of {bundle_id} could not be built on this node"
                )));
            }
        }
    }
}

/// `/<path>`, or nothing for the root.
fn at(path: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    }
}

/// The bundle the live routing serves `product/slug/path` from, `None` when it serves none there.
async fn routed(
    docs: &Arc<DocsBundles>,
    product: &str,
    slug: &str,
    path: &str,
) -> Result<Option<String>, AppError> {
    // Through reload, so a newer map also releases the indexes of the bundles it no longer holds.
    let map = docs.reload().await?;
    let cache = Arc::clone(&docs.cache);
    let (product, slug, path) = (product.to_owned(), slug.to_owned(), path.to_owned());
    let decision = tokio::task::spawn_blocking(move || {
        docs_bundles::decide(
            &map,
            &cache,
            Address {
                product: &product,
                slug: Some(&slug),
                path: &path,
                trailing: false,
            },
        )
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("docs probe task failed: {e}")))??;
    Ok(match decision {
        Decision::Page { bundle_id, .. } | Decision::Search { bundle_id, .. } => Some(bundle_id),
        _ => None,
    })
}

/// What is wrong with the body of a `200` search answer, `None` when nothing is; `must_find` asks for a hit.
fn search_problem(body: &[u8], must_find: bool) -> Option<&'static str> {
    match hits(body) {
        None => Some("did not answer a search result"),
        Some(0) if must_find => Some("found nothing"),
        Some(_) => None,
    }
}

/// The number of results in a `vyasa-docs-search/1` answer; `None` for a body that is not one.
fn hits(body: &[u8]) -> Option<usize> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("results")?
        .as_array()
        .map(Vec::len)
}

/// Asks `ask` of this node's public docs handlers, as a visitor's request would reach them. Only a search answer
/// comes with its body; a page answers its status and an empty body.
pub async fn in_process(
    state: &AppState,
    product: &str,
    slug: &str,
    ask: Ask,
) -> (StatusCode, Vec<u8>) {
    let state = State(state.clone());
    let headers = HeaderMap::new();
    let search = matches!(ask, Ask::Search(_));
    let response = match ask {
        Ask::Page(path) if path.is_empty() => {
            docs_bundles::version_root(
                state,
                Path((product.to_owned(), slug.to_owned())),
                RawQuery(None),
                Ok(Query(EntryParams::default())),
                headers,
            )
            .await
        }
        Ask::Page(path) => {
            docs_bundles::page(
                state,
                Path((product.to_owned(), slug.to_owned(), path)),
                RawQuery(None),
                Ok(Query(EntryParams::default())),
                Ok(Query(SearchParams::default())),
                headers,
            )
            .await
        }
        Ask::Search(word) => {
            let params = SearchParams {
                q: Some(word),
                format: Some("json".to_owned()),
                ..SearchParams::default()
            };
            docs_bundles::page(
                state,
                Path((product.to_owned(), slug.to_owned(), "_search".to_owned())),
                RawQuery(None),
                Ok(Query(EntryParams::default())),
                Ok(Query(params)),
                headers,
            )
            .await
        }
    };
    let status = response.status();
    if !search {
        return (status, Vec::new());
    }
    match axum::body::to_bytes(response.into_body(), MAX_SEARCH_BODY).await {
        Ok(body) => (status, body.to_vec()),
        Err(e) => {
            tracing::warn!(error = %e, "docs probe could not read an answer");
            (StatusCode::INTERNAL_SERVER_ERROR, Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_bundle_is_asked_whole_and_a_large_one_sampled() {
        assert_eq!(sample(&["", "a", "b"]), vec!["", "a", "b"]);
        assert_eq!(sample(&["a"]), vec!["", "a"], "the root is always asked");
        let many: Vec<String> = (0..100).map(|i| format!("p{i:03}")).collect();
        let refs: Vec<&str> = std::iter::once("")
            .chain(many.iter().map(String::as_str))
            .collect();
        let asked = sample(&refs);
        assert_eq!(asked.len(), 1 + SAMPLED_PAGES);
        assert_eq!(asked[0], "");
        assert_eq!(asked[1], "p000");
        assert_eq!(asked[2], "p005");
        assert_eq!(asked[SAMPLED_PAGES], "p095");
        assert_eq!(sample(&refs), asked, "the same pages each time");
    }

    #[test]
    fn hits_counts_results_only() {
        assert_eq!(hits(br#"{"results":[{"t":1},{"t":2}]}"#), Some(2));
        assert_eq!(hits(br#"{"results":[]}"#), Some(0));
        for other in [&b"<html>"[..], b"", b"{}", br#"{"results":3}"#] {
            assert_eq!(hits(other), None, "not a search answer");
        }
    }

    #[test]
    fn a_search_answer_must_be_one_and_hold_a_hit_when_there_is_something_to_find() {
        let (hit, empty) = (&br#"{"results":[{"t":1}]}"#[..], &br#"{"results":[]}"#[..]);
        for must_find in [true, false] {
            assert_eq!(search_problem(hit, must_find), None);
            assert_eq!(
                search_problem(b"<html>", must_find),
                Some("did not answer a search result")
            );
        }
        assert_eq!(search_problem(empty, true), Some("found nothing"));
        assert_eq!(search_problem(empty, false), None);
    }
}
