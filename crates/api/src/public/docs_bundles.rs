//! `/docs/{product}/…` served from docs bundles (docs bundles stage 2a), behind `VYASA_DOCS_BUNDLES`.
//!
//! axum (matchit) picks the most specific route, so these win over `/{type}/{*rest}` whatever the order, and a
//! route that matches does not fall through. So the handlers hand off themselves: when the product has no channel
//! at that address, the channel serves no bundle, or its bundle is not unpacked on this node yet, they answer what
//! [`routes::custom_entry`] answers for the same request. A site page or the docs plugin at those addresses keeps
//! working until a channel is active.
//!
//! [`decide`] is the whole routing decision, without I/O but the cache folder; the handlers only carry it out.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use vyasa_core::docs_bundles::{warm, Cache, ChannelMap, Channels, Lookup, Page, Resolve};
use vyasa_db::repo::docs_bundles::DocsBundlesRepo;

use super::routes::{self, EntryParams};
use crate::state::AppState;

/// The docs bundles of one instance: the cache folder, the channel map and the unpacks running now.
#[derive(Debug)]
pub struct DocsBundles {
    /// The unpacked bundles.
    pub cache: Arc<Cache>,
    /// The channel map, reloaded when its counter moves.
    pub channels: Channels,
    /// The bundles being unpacked now.
    pub unpacking: Arc<warm::Unpacking>,
    /// The two tables.
    pub repo: DocsBundlesRepo,
}

impl DocsBundles {
    /// Bundles unpacked under `cache_dir`, channels read through `repo`.
    #[must_use]
    pub fn new(cache_dir: PathBuf, repo: DocsBundlesRepo) -> Self {
        Self {
            cache: Arc::new(Cache::new(cache_dir)),
            channels: Channels::new(),
            unpacking: Arc::new(warm::Unpacking::default()),
            repo,
        }
    }
}

/// What a docs address answers.
#[derive(Debug)]
pub enum Decision {
    /// Not a bundle address: answer what the site answers there.
    HandOff,
    /// The channel is active but its bundle is not on this node yet: hand off, and unpack it.
    Cold(String),
    /// `302` (the latest version moves with each release).
    Found(String),
    /// `301` (one canonical address per page).
    Moved(String),
    /// A page of the bundle.
    Page {
        /// The channel's slug.
        slug: String,
        /// The page.
        page: Box<Page>,
    },
    /// An asset file of the bundle.
    Asset(PathBuf),
    /// Below an active version root, but not in its bundle: the themed 404.
    Missing,
}

/// A docs address: `/docs/{product}`, `/docs/{product}/{slug}` (`trailing` for the `/` form), or
/// `/docs/{product}/{slug}/{path}` with `path` as the request has it (it may end in `/`).
#[derive(Debug, Clone, Copy)]
pub struct Address<'a> {
    /// The product.
    pub product: &'a str,
    /// The version segment, absent for `/docs/{product}`.
    pub slug: Option<&'a str>,
    /// Below the version root; empty for the root.
    pub path: &'a str,
    /// The version root was asked for with a trailing `/`.
    pub trailing: bool,
}

/// The routing decision for `addr`.
///
/// # Errors
/// An internal error when an unpacked bundle cannot be read.
pub fn decide(
    map: &ChannelMap,
    cache: &Cache,
    addr: Address<'_>,
) -> Result<Decision, vyasa_common::AppError> {
    let product = addr.product;
    let Some(slug) = addr.slug else {
        return Ok(map.latest_active(product).map_or(Decision::HandOff, |c| {
            Decision::Found(format!("/docs/{product}/{}", c.slug))
        }));
    };
    let (channel, bundle_id) = match map.resolve(product, slug) {
        Resolve::Active { channel, bundle_id } => (channel, bundle_id),
        Resolve::Inactive(_) => return Ok(Decision::HandOff),
        Resolve::NoChannel => {
            // A dotted version (`0.3`) is the hyphenated slug (`0-3`), as for the plugin's pages.
            let canonical = vyasa_common::slugify(slug);
            if slug.contains('.')
                && canonical != slug
                && matches!(map.resolve(product, &canonical), Resolve::Active { .. })
            {
                return Ok(Decision::Moved(address(product, &canonical, addr.path)));
            }
            return Ok(Decision::HandOff);
        }
    };
    if !cache.is_unpacked(bundle_id) {
        return Ok(Decision::Cold(bundle_id.to_owned()));
    }
    if addr.trailing {
        return Ok(Decision::Moved(address(product, slug, "")));
    }
    let path = addr.path;
    if let Some(trimmed) = path.strip_suffix('/') {
        return Ok(Decision::Moved(address(
            product,
            slug,
            trimmed.trim_end_matches('/'),
        )));
    }
    if let Some(name) = path.strip_prefix("_assets/") {
        return Ok(cache
            .asset(bundle_id, name)?
            .map_or(Decision::Missing, Decision::Asset));
    }
    Ok(match cache.lookup(bundle_id, path)? {
        Lookup::Page(page) => Decision::Page {
            slug: channel.slug.clone(),
            page,
        },
        Lookup::Redirect(to) => Decision::Moved(address(product, slug, &to)),
        Lookup::Missing => Decision::Missing,
    })
}

/// `/docs/{product}/{slug}` or `/docs/{product}/{slug}/{path}`.
fn address(product: &str, slug: &str, path: &str) -> String {
    if path.is_empty() {
        format!("/docs/{product}/{slug}")
    } else {
        format!("/docs/{product}/{slug}/{path}")
    }
}

/// `GET /docs/{product}`.
pub async fn product_root(
    State(state): State<AppState>,
    Path(product): Path<String>,
    query: Query<EntryParams>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: None,
        path: "",
        trailing: false,
    };
    serve(state, addr, product.clone(), query, headers).await
}

/// `GET /docs/{product}/{slug}`.
pub async fn version_root(
    State(state): State<AppState>,
    Path((product, slug)): Path<(String, String)>,
    query: Query<EntryParams>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: Some(&slug),
        path: "",
        trailing: false,
    };
    let rest = format!("{product}/{slug}");
    serve(state, addr, rest, query, headers).await
}

/// `GET /docs/{product}/{slug}/`.
pub async fn version_root_slash(
    State(state): State<AppState>,
    Path((product, slug)): Path<(String, String)>,
    query: Query<EntryParams>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: Some(&slug),
        path: "",
        trailing: true,
    };
    let rest = format!("{product}/{slug}/");
    serve(state, addr, rest, query, headers).await
}

/// `GET /docs/{product}/{slug}/{*path}`.
pub async fn page(
    State(state): State<AppState>,
    Path((product, slug, path)): Path<(String, String, String)>,
    query: Query<EntryParams>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: Some(&slug),
        path: &path,
        trailing: false,
    };
    let rest = format!("{product}/{slug}/{path}");
    serve(state, addr, rest, query, headers).await
}

/// Carries out [`decide`]; `rest` is the address below `/docs/` for the hand-off.
async fn serve(
    state: AppState,
    addr: Address<'_>,
    rest: String,
    query: Query<EntryParams>,
    headers: HeaderMap,
) -> Response {
    let Some(docs) = state.docs_bundles.clone() else {
        return hand_off(state, rest, query, headers).await;
    };
    let map = match docs.channels.current(&docs.repo).await {
        Ok(map) => map,
        Err(e) => {
            // The site's own answer, rather than an error page, while the channels cannot be read.
            tracing::warn!(error = %e, "docs channels could not be read");
            return hand_off(state, rest, query, headers).await;
        }
    };
    let decision = {
        let cache = Arc::clone(&docs.cache);
        let (product, slug, path) = (
            addr.product.to_owned(),
            addr.slug.map(str::to_owned),
            addr.path.to_owned(),
        );
        let trailing = addr.trailing;
        let map = Arc::clone(&map);
        // A page read is a stat and two small reads; off the async workers all the same.
        tokio::task::spawn_blocking(move || {
            decide(
                &map,
                &cache,
                Address {
                    product: &product,
                    slug: slug.as_deref(),
                    path: &path,
                    trailing,
                },
            )
        })
        .await
    };
    match decision {
        Ok(Ok(Decision::HandOff)) => hand_off(state, rest, query, headers).await,
        Ok(Ok(Decision::Cold(bundle_id))) => {
            unpack_in_background(&state, &docs, bundle_id);
            hand_off(state, rest, query, headers).await
        }
        Ok(Ok(Decision::Found(to))) => redirect(StatusCode::FOUND, &to),
        Ok(Ok(Decision::Moved(to))) => redirect(StatusCode::MOVED_PERMANENTLY, &to),
        Ok(Ok(Decision::Page { slug, page })) => page_response(&slug, &page),
        Ok(Ok(Decision::Asset(file))) => asset_response(file).await,
        Ok(Ok(Decision::Missing)) => routes::missing(&state).await,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "docs bundle read failed");
            crate::public::errors::internal_error()
        }
        Err(e) => {
            tracing::error!(error = %e, "docs bundle task failed");
            crate::public::errors::internal_error()
        }
    }
}

/// What `/docs/{rest}` answers without bundles.
async fn hand_off(
    state: AppState,
    rest: String,
    query: Query<EntryParams>,
    headers: HeaderMap,
) -> Response {
    Box::pin(routes::custom_entry(
        State(state),
        Path(("docs".to_owned(), rest)),
        query,
        headers,
    ))
    .await
}

/// Unpacks every active bundle missing from this node, the latest channels first ([`warm::PARALLEL`] at a time),
/// without holding up the boot. Nothing when docs bundles are off.
pub fn warm_on_boot(state: &AppState) {
    let Some(docs) = state.docs_bundles.clone() else {
        return;
    };
    let storage: Arc<dyn vyasa_core::media::StorageBackend> = state.media_storage.clone();
    tokio::spawn(async move {
        let map = match docs.channels.current(&docs.repo).await {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!(error = %e, "docs channels could not be read at boot");
                return;
            }
        };
        warm::warm(
            map.active_bundles(),
            storage,
            Arc::clone(&docs.cache),
            Arc::clone(&docs.unpacking),
        )
        .await;
    });
}

/// Starts unpacking `bundle_id` unless that is already running.
fn unpack_in_background(state: &AppState, docs: &Arc<DocsBundles>, bundle_id: String) {
    if docs.unpacking.contains(&bundle_id) {
        return;
    }
    let storage = Arc::clone(&state.media_storage);
    let docs = Arc::clone(docs);
    tokio::spawn(async move {
        if let Err(e) =
            warm::ensure(&bundle_id, storage.as_ref(), &docs.cache, &docs.unpacking).await
        {
            tracing::warn!(bundle_id = %bundle_id, error = %e, "docs bundle did not unpack");
        }
    });
}

fn redirect(status: StatusCode, to: &str) -> Response {
    match HeaderValue::from_str(to) {
        Ok(value) => (status, [(header::LOCATION, value)]).into_response(),
        Err(_) => crate::public::errors::internal_error(),
    }
}

/// The page in a bare document. Step 4 of stage 2a replaces this with the theme's docs layout.
fn page_response(slug: &str, page: &Page) -> Response {
    let title = page.meta["title"].as_str().unwrap_or(slug);
    let html = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title></head>\
         <body><main class=\"docs-page\">{}</main></body></html>\n",
        escape(title),
        page.html
    );
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html,
    )
        .into_response()
}

fn escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// An asset: content-addressed, so cached for a year. An SVG gets the media route's sandbox headers.
async fn asset_response(file: PathBuf) -> Response {
    let bytes = match tokio::fs::read(&file).await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(file = %file.display(), error = %e, "docs asset read failed");
            return crate::public::errors::internal_error();
        }
    };
    let kind = file
        .extension()
        .and_then(|e| e.to_str())
        .map_or("application/octet-stream", content_type);
    let mut response = (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(kind)),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        bytes,
    )
        .into_response();
    for (name, value) in crate::rest::media::svg_headers(kind) {
        response.headers_mut().insert(name, value);
    }
    response
}

/// The content type of an asset by extension. SVG is served as an image, never as a document.
fn content_type(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
#[path = "docs_bundles_tests.rs"]
mod tests;
