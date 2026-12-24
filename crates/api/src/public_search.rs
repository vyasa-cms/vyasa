//! What a visitor who is not signed in can find and read on this site:
//! posts, pages, public custom types and docs, in one list of pages.
//!
//! For code that acts for the public (a question answered from the site's own
//! pages), so neither function takes a principal: there is no caller to pass
//! by mistake, and an editor asking gets what a visitor gets.
//!
//! The search index only proposes entries. Whether one may be shown is decided
//! on the stored row ([`crate::policy::is_public_entry`]), when it is found and
//! again when it is read, and its text comes from that row: the index may
//! still hold words an author has removed.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the feature that answers questions from the site's pages is its first caller"
    )
)]

use std::sync::Arc;

use vyasa_common::AppError;
use vyasa_core::docs_bundles::chrome::address;
use vyasa_core::docs_bundles::{Lookup, Resolve};
use vyasa_db::content_models::PostRow;
use vyasa_search::docs::MAX_QUERY_BYTES;
use vyasa_search::{IndexManager, Scope, SearchHit};

use crate::public::docs_bundles::DocsBundles;
use crate::public::docs_search::{build_in_background, search_version, Hit, NotSearched};
use crate::state::AppState;

mod text;

#[cfg(test)]
pub(crate) mod tests;

/// The most pages one search returns.
pub const MAX_PAGES: usize = 50;

/// The most hits of one docs version that are looked at to fill a list.
const MAX_DOCS_CANDIDATES: usize = 800;

/// Where to read a page that was found: give it to [`read`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PageRef {
    /// A post, page or entry of a custom type.
    Entry(i64),
    /// A page of the docs of one version of a product.
    Docs {
        /// The product.
        product: String,
        /// The slug of the version.
        version: String,
        /// The path inside the version; empty for its front page.
        path: String,
    },
}

/// The docs versions a search covers.
#[derive(Clone, Copy)]
pub enum DocsVersions<'a> {
    /// The default version of each product. A product that has none is reported as missing.
    Default,
    /// The default versions first, then the active ones whose slug the test
    /// takes. When it takes any, every version of a product without a default
    /// is searched: nothing says which of them to leave out.
    DefaultAnd(&'a (dyn Fn(&str) -> bool + Sync)),
}

/// One page found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Where to read it.
    pub page: PageRef,
    /// Its title.
    pub title: String,
    /// Its address on this site.
    pub url: String,
}

/// Something a search did not cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    /// Posts, pages and custom types: their index is absent, failed, or is
    /// still empty on a site that has entries to find. An index that is only
    /// partly filled is not noticed.
    Entries,
    /// The docs of every product: the versions could not be loaded.
    AllDocs,
    /// One version of the docs of a product.
    Docs {
        /// The product.
        product: String,
        /// The slug of the version.
        version: String,
        /// Whether it is expected soon: its index is being built.
        building: bool,
    },
}

/// The outcome of a search. No pages means "nothing matches" only when
/// `missing` is empty too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Results {
    /// The pages, best first.
    pub pages: Vec<Found>,
    /// What was not searched.
    pub missing: Vec<Missing>,
}

/// A page as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageText {
    /// Its title.
    pub title: String,
    /// Its address on this site.
    pub url: String,
    /// Its text, paragraphs separated by an empty line.
    pub text: String,
}

/// The entries the index proposes for `term`, best first. They may be hidden
/// or changed since: check the stored row before showing one.
pub fn candidates(
    index: &IndexManager,
    term: &str,
    scope: &Scope,
    limit: usize,
) -> Result<Vec<(i64, SearchHit)>, AppError> {
    Ok(index
        .search_scoped(term, scope, limit, 0)?
        .into_iter()
        .filter_map(|hit| i64::try_from(hit.id).ok().map(|id| (id, hit)))
        .collect())
}

/// The pages anyone can open that match `query`, at most `limit`
/// (1..=[`MAX_PAGES`]). Never waits for an index to be built.
///
/// # Errors
/// A query over [`MAX_QUERY_BYTES`], or a database failure.
pub async fn search(
    state: &AppState,
    query: &str,
    versions: DocsVersions<'_>,
    limit: usize,
) -> Result<Results, AppError> {
    let query = query.trim();
    if query.len() > MAX_QUERY_BYTES {
        return Err(AppError::validation(format!(
            "the search is longer than {MAX_QUERY_BYTES} bytes"
        )));
    }
    if query.is_empty() {
        return Ok(Results::default());
    }
    let limit = limit.clamp(1, MAX_PAGES);
    let mut missing = Vec::new();
    let mut lists = vec![entries(state, query, limit, &mut missing).await?];
    lists.extend(docs_pages(state, query, versions, limit, &mut missing).await?);
    Ok(Results {
        pages: take_in_turn(lists, limit),
        missing,
    })
}

/// The first of each list, then the second of each, up to `limit`. The scores
/// of two indexes do not compare, so none of them can order the whole.
fn take_in_turn(lists: Vec<Vec<Found>>, limit: usize) -> Vec<Found> {
    let mut lists: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::new();
    loop {
        let before = out.len();
        for list in &mut lists {
            if out.len() == limit {
                return out;
            }
            out.extend(list.next());
        }
        if out.len() == before {
            return out;
        }
    }
}

async fn entries(
    state: &AppState,
    query: &str,
    limit: usize,
    missing: &mut Vec<Missing>,
) -> Result<Vec<Found>, AppError> {
    let Some(index) = state.search_index.as_ref() else {
        missing.push(Missing::Entries);
        return Ok(Vec::new());
    };
    // Twice as many as asked for: stale ones are dropped below.
    let proposed = match candidates(index, query, &Scope::default(), limit * 2) {
        Ok(proposed) => proposed,
        Err(e) => {
            tracing::warn!(error = %e, "public search of entries failed");
            missing.push(Missing::Entries);
            return Ok(Vec::new());
        }
    };
    // A new server fills its index in the background after it starts.
    if proposed.is_empty() && index.doc_count() == 0 {
        let unfilled = match crate::search_indexer::searchable_count(state).await {
            Ok(count) => count > 0,
            Err(e) => {
                tracing::warn!(error = %e, "could not count the entries to search");
                true
            }
        };
        if unfilled {
            missing.push(Missing::Entries);
        }
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (id, _) in proposed {
        if out.len() == limit {
            break;
        }
        let Some(row) = public_entry(state, id).await? else {
            continue;
        };
        // The author asked search engines to leave it out.
        if crate::search_indexer::asks_noindex(&row.meta) {
            continue;
        }
        out.push(Found {
            page: PageRef::Entry(id),
            url: crate::permalinks::path(state, &row).await,
            title: row.title,
        });
    }
    Ok(out)
}

/// The stored entry, if anyone may open it now.
async fn public_entry(state: &AppState, id: i64) -> Result<Option<PostRow>, AppError> {
    let row = match state.posts.get(id).await {
        Ok(row) => row,
        Err(AppError::NotFound { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(crate::policy::is_public_entry(state, &row)
        .await
        .then_some(row))
}

/// One version to search.
struct Target {
    product: String,
    version: String,
    bundle_id: String,
}

/// One list of pages per version searched, default versions first.
async fn docs_pages(
    state: &AppState,
    query: &str,
    versions: DocsVersions<'_>,
    limit: usize,
    missing: &mut Vec<Missing>,
) -> Result<Vec<Vec<Found>>, AppError> {
    let Some(docs) = state.docs_bundles.as_ref() else {
        return Ok(Vec::new());
    };
    let Some(request) = docs.map_for_request().await else {
        missing.push(Missing::AllDocs);
        return Ok(Vec::new());
    };
    let map = &request.map;
    let takes = |slug: &str| match versions {
        DocsVersions::Default => false,
        DocsVersions::DefaultAnd(test) => test(slug),
    };
    let takes_any = map.products().any(|product| {
        let default = map.latest_active(product).map(|c| c.slug.as_str());
        map.channels(product).iter().any(|c| {
            c.active_bundle.is_some() && Some(c.slug.as_str()) != default && takes(&c.slug)
        })
    });
    let (mut targets, mut others) = (Vec::new(), Vec::new());
    for product in map.products() {
        let default = map.latest_active(product).map(|c| c.slug.as_str());
        for channel in map.channels(product) {
            let Some(bundle_id) = channel.active_bundle.clone() else {
                continue;
            };
            let list = if Some(channel.slug.as_str()) == default {
                &mut targets
            } else if takes(&channel.slug) || (takes_any && default.is_none()) {
                &mut others
            } else {
                if default.is_none() {
                    missing.push(Missing::Docs {
                        product: product.to_owned(),
                        version: channel.slug.clone(),
                        building: false,
                    });
                }
                continue;
            };
            list.push(Target {
                product: product.to_owned(),
                version: channel.slug.clone(),
                bundle_id,
            });
        }
    }
    targets.append(&mut others);
    let (docs, query) = (Arc::clone(docs), query.to_owned());
    let (lists, unsearched) =
        tokio::task::spawn_blocking(move || search_targets(&docs, targets, &query, limit))
            .await
            .map_err(|e| AppError::internal_msg(format!("the docs search task failed: {e}")))?;
    missing.extend(unsearched);
    Ok(lists)
}

/// Searches each target; one that is not ready has its index build started and is reported.
fn search_targets(
    docs: &Arc<DocsBundles>,
    targets: Vec<Target>,
    query: &str,
    limit: usize,
) -> (Vec<Vec<Found>>, Vec<Missing>) {
    use crate::public::docs_search::IndexState;
    let (mut lists, mut missing) = (Vec::new(), Vec::new());
    for t in targets {
        let searched = if docs.cache.is_unpacked(&t.bundle_id) {
            offered_hits(docs, &t, query, limit)
        } else {
            Err(NotSearched::Failed)
        };
        match searched {
            Ok(hits) => lists.push(
                hits.into_iter()
                    .map(|h| docs_found(&t.product, h))
                    .collect(),
            ),
            Err(reason) => {
                let mut building = false;
                if reason == NotSearched::NotBuilt {
                    building = matches!(
                        docs.search.state(&t.bundle_id),
                        IndexState::Missing | IndexState::Building
                    );
                    build_in_background(docs, t.bundle_id);
                }
                missing.push(Missing::Docs {
                    product: t.product,
                    version: t.version,
                    building,
                });
            }
        }
    }
    (lists, missing)
}

/// The best `limit` hits of one version that may be offered. Hits that may not
/// be are dropped after the search, so it looks further down when they took
/// the places of others, to [`MAX_DOCS_CANDIDATES`] at most.
fn offered_hits(
    docs: &DocsBundles,
    t: &Target,
    query: &str,
    limit: usize,
) -> Result<Vec<Hit>, NotSearched> {
    let mut wanted = limit * 2;
    loop {
        let mut hits = search_version(docs, &t.version, &t.bundle_id, query, wanted)?;
        // Without the bundle's own index no page of it can be looked up.
        if docs.cache.index(&t.bundle_id).is_err() {
            return Err(NotSearched::Failed);
        }
        let last = hits.len() < wanted || wanted >= MAX_DOCS_CANDIDATES;
        hits.retain(|h| offers_docs_page(docs, &t.bundle_id, &h.hit.path));
        if last || hits.len() >= limit {
            hits.truncate(limit);
            return Ok(hits);
        }
        wanted = (wanted * 4).min(MAX_DOCS_CANDIDATES);
    }
}

/// Whether the bundle has this page and its author did not ask search engines
/// to leave it out. A page that cannot be read is not offered.
fn offers_docs_page(docs: &DocsBundles, bundle_id: &str, path: &str) -> bool {
    match docs.cache.lookup(bundle_id, path) {
        Ok(Lookup::Page(page)) => {
            page.meta
                .get("noindex")
                .and_then(serde_json::Value::as_bool)
                != Some(true)
        }
        Ok(_) => false,
        Err(e) => {
            tracing::warn!(error = %e, bundle_id, path, "a docs page that was found cannot be read");
            false
        }
    }
}

fn docs_found(product: &str, found: Hit) -> Found {
    Found {
        url: address(product, &found.version, &found.hit.path),
        title: found.hit.title,
        page: PageRef::Docs {
            product: product.to_owned(),
            version: found.version,
            path: found.hit.path,
        },
    }
}

/// The title and text of `page` as they are now, or `None` when it is not
/// there or not open to everyone (the two are not told apart).
///
/// The text of an entry is its excerpt and its Markdown mirror, so:
/// - an entry marked `noindex` is read: that keeps it out of a search, and
///   anyone can still open it;
/// - the body is there even when the entry's own layout has no section for it;
/// - a pattern, a form or a plugin block that is filled in when the page is
///   rendered is absent.
///
/// The text has no size limit: a caller that needs one cuts it.
///
/// # Errors
/// A database failure, or a docs page that cannot be read from disk.
pub async fn read(state: &AppState, page: &PageRef) -> Result<Option<PageText>, AppError> {
    match page {
        PageRef::Entry(id) => {
            let Some(row) = public_entry(state, *id).await? else {
                return Ok(None);
            };
            let mut text = String::new();
            if let Some(excerpt) = row.excerpt.as_deref().map(str::trim) {
                if !excerpt.is_empty() {
                    text = format!("{excerpt}\n\n");
                }
            }
            text.push_str(&crate::public::routes::entry_markdown(state, &row).await);
            Ok(Some(PageText {
                url: crate::permalinks::path(state, &row).await,
                title: row.title,
                text: text.trim().to_owned(),
            }))
        }
        PageRef::Docs {
            product,
            version,
            path,
        } => read_docs(state, product, version, path).await,
    }
}

async fn read_docs(
    state: &AppState,
    product: &str,
    version: &str,
    path: &str,
) -> Result<Option<PageText>, AppError> {
    let Some(docs) = state.docs_bundles.as_ref() else {
        return Ok(None);
    };
    let Some(request) = docs.map_for_request().await else {
        return Err(AppError::internal_msg("the docs versions are not loaded"));
    };
    let Resolve::Active { bundle_id, .. } = request.map.resolve(product, version) else {
        return Ok(None);
    };
    let url = address(product, version, path);
    let (docs, id, path) = (Arc::clone(docs), bundle_id.to_owned(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        let page = match docs.cache.lookup(&id, &path) {
            Ok(Lookup::Page(page)) => page,
            // Not found: the bundle is not on this server's disk (yet).
            Ok(_) | Err(AppError::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        let title = page.meta.get("title").and_then(serde_json::Value::as_str);
        Ok(Some(PageText {
            title: title.unwrap_or_default().to_owned(),
            url,
            text: text::of_html(&page.html),
        }))
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("the docs page task failed: {e}")))?
}
