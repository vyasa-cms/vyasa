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

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use vyasa_core::docs_bundles::chrome::address;
use vyasa_core::docs_bundles::preview;
use vyasa_core::docs_bundles::{
    warm, Cache, ChannelMap, Channels, Chrome, Context, Lookup, Page, Resolve,
};
use vyasa_db::repo::docs_bundles::DocsBundlesRepo;
use vyasa_themes::{PageContext, TemplateType};

use super::docs_search::{self, DocsSearch, SearchParams, Searched};
use super::page_meta;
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
    /// The bundles' search indexes.
    pub search: DocsSearch,
    /// When the last "channels could not be read" warning was logged (unix seconds), so a database outage logs
    /// once per [`STALE_WARN_EVERY`], not once per request.
    stale_warned: std::sync::atomic::AtomicU64,
    /// When the last channel read failed: for [`READ_PAUSE`] after it requests serve the held map without a read.
    read_failed_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// The theme of the last page served with a fresh read, for the pages served while the database is down.
    theme: HeldTheme,
}

/// The theme a docs page falls back to while the database does not answer.
#[derive(Default)]
struct HeldTheme(std::sync::Mutex<Option<Arc<routes::ThemeBundle>>>);

impl std::fmt::Debug for HeldTheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HeldTheme")
    }
}

impl HeldTheme {
    fn get(&self) -> Option<Arc<routes::ThemeBundle>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set(&self, theme: &Arc<routes::ThemeBundle>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(theme));
    }
}

/// The channel map a request serves from, and whether it is the one held since the last read (the read failed).
#[derive(Debug, Clone)]
pub struct RequestMap {
    /// The map.
    pub map: Arc<ChannelMap>,
    /// Whether the database did not answer: the page is then served without asking it.
    pub held: bool,
}

/// How long a request waits for the channel counter (and a docs page for the active theme) before it serves from
/// what it holds.
const CHANNEL_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
/// After a failed channel read, how long requests serve the held map without reading (no waiter per request on a
/// pool that does not answer).
const READ_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);
/// While the database does not answer, the longest a docs page not in the render cache may take to render before
/// the request gets the error page.
const HELD_RENDER_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
/// The least time between two "channels could not be read" warnings.
const STALE_WARN_EVERY: u64 = 60;

impl DocsBundles {
    /// Bundles unpacked under `cache_dir`, channels read through `repo`.
    #[must_use]
    pub fn new(cache_dir: PathBuf, repo: DocsBundlesRepo) -> Self {
        Self {
            search: DocsSearch::new(DocsSearch::root_of(&cache_dir)),
            cache: Arc::new(Cache::new(cache_dir)),
            channels: Channels::new(),
            unpacking: Arc::new(warm::Unpacking::default()),
            repo,
            stale_warned: std::sync::atomic::AtomicU64::new(0),
            read_failed_at: std::sync::Mutex::new(None),
            theme: HeldTheme::default(),
        }
    }

    fn read_failed_at(&self) -> std::sync::MutexGuard<'_, Option<std::time::Instant>> {
        self.read_failed_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The current channel map from the database. When it is a new map, the bundles no channel serves or keeps as
    /// last-good any more are forgotten: their page index and their open search index.
    ///
    /// # Errors
    /// A database error.
    pub async fn reload(&self) -> Result<Arc<ChannelMap>, vyasa_common::AppError> {
        let before = self.channels.snapshot().version;
        let map = self.channels.current(&self.repo).await?;
        if map.version != before {
            // The installed map, not the one this call read: two reloads that end out of order keep what the
            // newer map holds.
            self.forget_unheld(&self.channels.snapshot());
        }
        Ok(map)
    }

    /// Drops the page and search indexes of the bundles `map` neither serves nor keeps as last-good.
    fn forget_unheld(&self, map: &ChannelMap) {
        let keep = map.held_bundles();
        self.cache.retain(&keep);
        self.search.retain(&keep);
    }

    /// The channel map a request serves from: [`Self::reload`] within [`CHANNEL_READ_TIMEOUT`], else the map held
    /// since the last read, so docs pages stay up while the database is slow or down. For [`READ_PAUSE`] after a
    /// failed read the held map is served without a read. `None` only when no map was ever read.
    pub async fn map_for_request(&self) -> Option<RequestMap> {
        let paused = self
            .read_failed_at()
            .is_some_and(|at| at.elapsed() < READ_PAUSE);
        let held = if paused {
            self.channels.snapshot()
        } else {
            let error = match tokio::time::timeout(CHANNEL_READ_TIMEOUT, self.reload()).await {
                Ok(Ok(map)) => {
                    *self.read_failed_at() = None;
                    return Some(RequestMap { map, held: false });
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => format!("no answer within {} ms", CHANNEL_READ_TIMEOUT.as_millis()),
            };
            *self.read_failed_at() = Some(std::time::Instant::now());
            let held = self.channels.snapshot();
            self.warn_stale(&error, held.version.is_some());
            held
        };
        held.version.is_some().then_some(RequestMap {
            map: held,
            held: true,
        })
    }

    /// Logs a failed channel read, at most once per [`STALE_WARN_EVERY`].
    fn warn_stale(&self, error: &str, serving_held_map: bool) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let last = self.stale_warned.load(std::sync::atomic::Ordering::Relaxed);
        if now.saturating_sub(last) >= STALE_WARN_EVERY
            && self
                .stale_warned
                .compare_exchange(
                    last,
                    now,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
        {
            tracing::warn!(
                error = %error,
                serving_held_map,
                "docs channels could not be read"
            );
        }
    }

    /// The theme a docs page renders with: the active one, read within [`CHANNEL_READ_TIMEOUT`] unless the map is
    /// the held one, else the one of the last page served with a fresh read. The flag says the held one was used.
    async fn theme_for(
        &self,
        state: &AppState,
        held_map: bool,
    ) -> Result<(Arc<routes::ThemeBundle>, bool), Response> {
        if !held_map {
            match tokio::time::timeout(CHANNEL_READ_TIMEOUT, routes::load_bundle(state)).await {
                Ok(Ok(theme)) => {
                    self.theme.set(&theme);
                    return Ok((theme, false));
                }
                // No theme is active: not an outage, the site's answer stands.
                Ok(Err(r)) if r.status() == StatusCode::SERVICE_UNAVAILABLE => return Err(r),
                Ok(Err(_)) | Err(_) => {}
            }
        }
        self.theme
            .get()
            .map(|t| (t, true))
            .ok_or_else(crate::public::errors::internal_error)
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
        /// The bundle the channel serves.
        bundle_id: String,
        /// The page's path below the version root.
        path: String,
        /// The page.
        page: Box<Page>,
    },
    /// An asset file of the bundle.
    Asset(PathBuf),
    /// The version's search (`_search`; no page path starts with `_`).
    Search {
        /// The channel's slug.
        slug: String,
        /// The bundle the channel serves.
        bundle_id: String,
    },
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
    if path == "_search" {
        return Ok(Decision::Search {
            slug: channel.slug.clone(),
            bundle_id: bundle_id.to_owned(),
        });
    }
    if let Some(name) = path.strip_prefix("_assets/") {
        return Ok(cache
            .asset(bundle_id, name)?
            .map_or(Decision::Missing, Decision::Asset));
    }
    Ok(match cache.lookup(bundle_id, path)? {
        Lookup::Page(page) => Decision::Page {
            slug: channel.slug.clone(),
            bundle_id: bundle_id.to_owned(),
            path: path.to_owned(),
            page,
        },
        Lookup::Redirect(to) => Decision::Moved(address(product, slug, &to)),
        Lookup::Missing => Decision::Missing,
    })
}

/// `GET /docs/{product}`.
pub async fn product_root(
    State(state): State<AppState>,
    Path(product): Path<String>,
    RawQuery(raw): RawQuery,
    query: Result<Query<EntryParams>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: None,
        path: "",
        trailing: false,
    };
    let req = Req {
        rest: product.clone(),
        raw,
        query,
        headers,
    };
    serve(state, addr, req, None).await
}

/// `GET /docs/{product}/`: as `/docs/{product}`.
pub async fn product_root_slash(
    State(state): State<AppState>,
    Path(product): Path<String>,
    RawQuery(raw): RawQuery,
    query: Result<Query<EntryParams>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: None,
        path: "",
        trailing: true,
    };
    let req = Req {
        rest: format!("{product}/"),
        raw,
        query,
        headers,
    };
    serve(state, addr, req, None).await
}

/// `GET /docs/{product}/{slug}`.
pub async fn version_root(
    State(state): State<AppState>,
    Path((product, slug)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
    query: Result<Query<EntryParams>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: Some(&slug),
        path: "",
        trailing: false,
    };
    let req = Req {
        rest: format!("{product}/{slug}"),
        raw,
        query,
        headers,
    };
    serve(state, addr, req, None).await
}

/// `GET /docs/{product}/{slug}/`.
pub async fn version_root_slash(
    State(state): State<AppState>,
    Path((product, slug)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
    query: Result<Query<EntryParams>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: Some(&slug),
        path: "",
        trailing: true,
    };
    let req = Req {
        rest: format!("{product}/{slug}/"),
        raw,
        query,
        headers,
    };
    serve(state, addr, req, None).await
}

/// `GET /docs/{product}/{slug}/{*path}`, `_search` included.
pub async fn page(
    State(state): State<AppState>,
    Path((product, slug, path)): Path<(String, String, String)>,
    RawQuery(raw): RawQuery,
    query: Result<Query<EntryParams>, QueryRejection>,
    search: Result<Query<SearchParams>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let addr = Address {
        product: &product,
        slug: Some(&slug),
        path: &path,
        trailing: false,
    };
    let req = Req {
        rest: format!("{product}/{slug}/{path}"),
        raw,
        query,
        headers,
    };
    let search = search.map(|Query(p)| p).unwrap_or_default();
    serve(state, addr, req, Some(search)).await
}

/// What a docs request carries besides its address.
struct Req {
    /// The address below `/docs/`, for the hand-off.
    rest: String,
    /// The query string as sent, kept on a redirect.
    raw: Option<String>,
    /// The query as the site's entry route reads it; a bundle page and `_search` do not read it, so a value it
    /// refuses (`?page=x`) matters only on a hand-off.
    query: Result<Query<EntryParams>, QueryRejection>,
    headers: HeaderMap,
}

impl Req {
    /// `to` with the request's query string.
    fn with_query(&self, to: &str) -> String {
        match self.raw.as_deref().filter(|q| !q.is_empty()) {
            Some(q) => format!("{to}?{q}"),
            None => to.to_owned(),
        }
    }
}

/// Carries out [`decide`].
async fn serve(
    state: AppState,
    addr: Address<'_>,
    req: Req,
    search: Option<SearchParams>,
) -> Response {
    let Some(docs) = state.docs_bundles.clone() else {
        return hand_off(state, req).await;
    };
    let Some(RequestMap { map, held }) = docs.map_for_request().await else {
        // No map was ever read: the site's own answer, rather than an error page.
        return hand_off(state, req).await;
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
        Ok(Ok(Decision::HandOff)) => hand_off(state, req).await,
        Ok(Ok(Decision::Cold(bundle_id))) => {
            unpack_in_background(&state, &docs, bundle_id);
            hand_off(state, req).await
        }
        Ok(Ok(Decision::Found(to))) => redirect(StatusCode::FOUND, &req.with_query(&to)),
        Ok(Ok(Decision::Moved(to))) => {
            redirect(StatusCode::MOVED_PERMANENTLY, &req.with_query(&to))
        }
        Ok(Ok(Decision::Page {
            slug,
            bundle_id,
            path,
            page,
        })) => {
            let at = Served {
                product: addr.product.to_owned(),
                slug,
                bundle_id,
                path,
                preview: false,
            };
            let map = RequestMap { map, held };
            Box::pin(page_response(&state, &docs, &map, at, *page, &req.headers)).await
        }
        Ok(Ok(Decision::Asset(file))) => asset_response(file, PUBLIC_ASSET).await,
        Ok(Ok(Decision::Search { slug, bundle_id })) => {
            let at = Searched {
                product: addr.product,
                slug: &slug,
                bundle_id: &bundle_id,
            };
            let params = search.unwrap_or_default();
            Box::pin(docs_search::respond(
                &state,
                &docs,
                &map,
                at,
                params,
                &req.headers,
            ))
            .await
        }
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
async fn hand_off(state: AppState, req: Req) -> Response {
    // A query the entry route cannot read is the answer the site's route gives it (axum's rejection).
    let query = match req.query {
        Ok(query) => query,
        Err(rejection) => return rejection.into_response(),
    };
    Box::pin(routes::custom_entry(
        State(state),
        Path(("docs".to_owned(), req.rest)),
        query,
        req.headers,
    ))
    .await
}

/// How old a `.unpack-*` folder in the docs cache must be before the boot sweep removes it.
const STALE_UNPACK: std::time::Duration = std::time::Duration::from_secs(3600);

/// Removes stale unpack folders, then unpacks every active bundle missing from this node, the latest channels first ([`warm::PARALLEL`] at a time),
/// without holding up the boot. Nothing when docs bundles are off.
pub fn warm_on_boot(state: &AppState) {
    let Some(docs) = state.docs_bundles.clone() else {
        return;
    };
    let storage: Arc<dyn vyasa_core::media::StorageBackend> = state.media_storage.clone();
    tokio::spawn(async move {
        // What an unpack killed half-way left behind; younger folders may be another process's running unpack.
        // Bundle folders of another boot that never reached the disk whole (a crash before their marker).
        // The same for a killed search index build (`.build-*` in the search folder).
        let cache_dir = docs.cache.dir().to_path_buf();
        let search_dir = DocsSearch::root_of(&cache_dir);
        // No unpack runs beside the sweep: it could remove a folder an unpack has just renamed into place.
        let held = docs.unpacking.hold_all().await;
        let swept = tokio::task::spawn_blocking(move || {
            vyasa_core::docs_bundles::unpack::sweep_stale(&cache_dir, STALE_UNPACK)
                + vyasa_core::docs_bundles::unpack::sweep_unproven(
                    &cache_dir,
                    vyasa_core::docs_bundles::unpack::boot_id(),
                )
                + vyasa_core::docs_bundles::unpack::sweep_prefixed(
                    &search_dir,
                    ".build-",
                    STALE_UNPACK,
                )
        })
        .await
        .unwrap_or(0);
        drop(held);
        if swept > 0 {
            tracing::info!(
                folders = swept,
                "docs: removed stale unpack and unproven bundle folders"
            );
        }
        let map = match docs.reload().await {
            Ok(map) => map,
            Err(e) => {
                tracing::warn!(error = %e, "docs channels could not be read at boot");
                return;
            }
        };
        let order = map.active_bundles();
        warm::warm(
            order.clone(),
            storage,
            Arc::clone(&docs.cache),
            Arc::clone(&docs.unpacking),
        )
        .await;
        // Then the search indexes, one at a time, the latest channels first: a new index schema rebuilds here.
        for id in order {
            let docs = Arc::clone(&docs);
            let built = tokio::task::spawn_blocking(move || {
                if docs.cache.is_unpacked(&id) {
                    if let Err(e) = docs.search.ensure(&docs.cache, &id) {
                        tracing::warn!(bundle_id = %id, error = %e, "docs search index not built");
                    }
                }
            })
            .await;
            if let Err(e) = built {
                tracing::warn!(error = %e, "docs search index task failed");
            }
        }
    });
}

/// Starts unpacking `bundle_id` unless that is already running or failed recently; it waits for one of the
/// [`warm::PARALLEL`] slots it shares with the boot warm-up.
pub(super) fn unpack_in_background(state: &AppState, docs: &Arc<DocsBundles>, bundle_id: String) {
    // Running, refused, or failed within the backoff: nothing to start, and nothing to log on every request.
    if docs.unpacking.contains(&bundle_id) || docs.unpacking.waits_after_failure(&bundle_id) {
        return;
    }
    let storage = Arc::clone(&state.media_storage);
    let docs = Arc::clone(docs);
    tokio::spawn(async move {
        match warm::ensure(&bundle_id, storage.as_ref(), &docs.cache, &docs.unpacking).await {
            Ok(()) => docs_search::build_in_background(&docs, bundle_id),
            Err(e) => {
                tracing::warn!(bundle_id = %bundle_id, error = %e, "docs bundle did not unpack");
            }
        }
    });
}

/// `GET /api/v1/docs/status`: per channel the bundle it serves, the commit and page count, and whether this node has
/// it unpacked, is unpacking it, and has its search index, so the docs monitor tells a cold node from a broken one.
/// Public: it says nothing the docs pages do not.
pub async fn status(State(state): State<AppState>) -> Response {
    let Some(docs) = state.docs_bundles.clone() else {
        return axum::Json(serde_json::json!({ "enabled": false, "channels": [] })).into_response();
    };
    let map = match docs.reload().await {
        Ok(map) => map,
        Err(e) => {
            tracing::warn!(error = %e, "docs channels could not be read");
            return crate::public::errors::internal_error();
        }
    };
    let report = tokio::task::spawn_blocking(move || status_of(&docs, &map)).await;
    match report {
        Ok(body) => {
            let mut r = axum::Json(body).into_response();
            r.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            r
        }
        Err(e) => {
            tracing::error!(error = %e, "docs status task failed");
            crate::public::errors::internal_error()
        }
    }
}

/// The status body of [`status`].
#[must_use]
pub fn status_of(docs: &DocsBundles, map: &ChannelMap) -> serde_json::Value {
    let mut products: Vec<&str> = map.products().collect();
    products.sort_unstable();
    let mut channels = Vec::new();
    for product in products {
        for c in map.channels(product) {
            let bundle = c.active_bundle.as_deref();
            let unpacked = bundle.is_some_and(|id| docs.cache.is_unpacked(id));
            let manifest = bundle
                .filter(|_| unpacked)
                .and_then(|id| docs.cache.index(id).ok());
            channels.push(serde_json::json!({
                "product": product,
                "slug": c.slug,
                "label": c.label,
                "latest": c.latest,
                "frozen": c.frozen,
                "bundle_id": bundle,
                "commit": manifest.as_ref().map(|i| i.manifest.source.commit.clone()),
                "pages": manifest.as_ref().map(|i| i.manifest.page_count),
                "unpacked": unpacked,
                "unpacking": bundle.is_some_and(|id| docs.unpacking.contains(id)),
                "search": bundle.map(|id| docs.search.state(id)),
            }));
        }
    }
    serde_json::json!({
        "enabled": true,
        "channels_version": map.version,
        "channels": channels,
    })
}

fn redirect(status: StatusCode, to: &str) -> Response {
    match HeaderValue::from_str(to) {
        Ok(value) => (status, [(header::LOCATION, value)]).into_response(),
        Err(_) => crate::public::errors::internal_error(),
    }
}

/// Where a bundled page is served.
pub(super) struct Served {
    /// The product.
    pub product: String,
    /// The channel's slug (for a preview, the bundle's own version slug).
    pub slug: String,
    /// The bundle.
    pub bundle_id: String,
    /// The page's path below the version root.
    pub path: String,
    /// Served at `/docs/_preview/<bundle_id>/…` ([`super::docs_preview`]): never cached or indexed, and the bundle's
    /// links to its channel address point at the preview.
    pub preview: bool,
}

/// The render cache key of a bundled page: the theme version, the bundle, the page, the channel map's version (the
/// switcher and the banner read the channels) and which of the product's active bundles this node has unpacked (one
/// digit per channel in switcher order: the switcher, banner and canonical link only to those). A page drawn while
/// one is cold has its own entry, replaced once that bundle is here.
fn page_key(theme_version: &str, map: &ChannelMap, cache: &Cache, at: &Served) -> String {
    let here: String = map
        .channels(&at.product)
        .iter()
        .filter_map(|c| c.active_bundle.as_deref())
        .map(|id| if cache.is_unpacked(id) { '1' } else { '0' })
        .collect();
    format!(
        "{}docs:{}/{}:{}:{}:c{}:u{here}",
        vyasa_themes::keys::version_prefix(theme_version),
        at.product,
        at.slug,
        at.bundle_id,
        at.path,
        map.version.unwrap_or_default()
    )
}

/// A bundled page in the active theme's docs layout (`page-docs.html`, which a theme may override), through the
/// render cache ([`page_key`]), with a strong ETag over the body and `304` on `If-None-Match`. A change to the
/// site's options empties the render cache, as for every other page. A preview is rendered on each request and
/// answered `private, no-store` and `noindex`.
///
/// While the database does not answer (the map is the held one, or the theme read failed) the page is served with
/// the theme of the last fresh request and without reading the database before the render cache: a page served
/// once stays up. A page not in the cache then gets [`HELD_RENDER_TIMEOUT`] to render.
pub(super) async fn page_response(
    state: &AppState,
    docs: &Arc<DocsBundles>,
    map: &RequestMap,
    at: Served,
    page: Page,
    headers: &HeaderMap,
) -> Response {
    let (theme, held_theme) = match docs.theme_for(state, map.held).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let degraded = map.held || held_theme;
    let map = &map.map;
    let preview = at.preview.then(|| preview::address(&at.bundle_id, ""));
    let key = Some(page_key(theme.version(), map, &docs.cache, &at));
    let origin = crate::feeds::origin_from_headers(headers);
    let (chrome_product, chrome_slug) = (at.product.clone(), at.slug.clone());
    let render = Box::pin(async {
        let chrome = {
            let (cache, map) = (Arc::clone(&docs.cache), Arc::clone(map));
            let url = if at.preview {
                preview::address(&at.bundle_id, &at.path)
            } else {
                address(&at.product, &at.slug, &at.path)
            };
            let Served {
                product,
                slug,
                bundle_id,
                path,
                preview: _,
            } = at;
            tokio::task::spawn_blocking(move || {
                chrome_of(&cache, &map, &product, &slug, &bundle_id, &path, &page)
            })
            .await
            .map_err(routes::internal)?
            .map(|(chrome, html)| (chrome, html, url))
            .map_err(routes::internal)?
        };
        let (mut chrome, mut body, url) = chrome;
        if let Some(to) = &preview {
            let (product, slug) = (&chrome_product, &chrome_slug);
            let moved = |html: &str| preview::rebase(html, product, slug, to);
            body = moved(&body);
            chrome.sidebar = moved(&chrome.sidebar);
            chrome.pager = moved(&chrome.pager);
            chrome.breadcrumbs = moved(&chrome.breadcrumbs);
            chrome.canonical_path = None;
        }
        let site = page_meta::SiteContext::load(state, &origin).await;
        let mut head = page_meta::Head::page(&url, &chrome.title, &chrome.description);
        head.indexable = !chrome.noindex && preview.is_none();
        head.canonical_path = chrome.canonical_path.clone();
        let ctx = PageContext {
            title: chrome.title.clone(),
            post_title: Some(chrome.title),
            post_type_slug: Some("docs".to_owned()),
            regions_extra: vec![
                ("content".to_owned(), body),
                ("docsnav".to_owned(), chrome.sidebar),
                ("docs_switcher".to_owned(), chrome.switcher),
                ("docs_banner".to_owned(), chrome.banner),
                ("breadcrumbs".to_owned(), chrome.breadcrumbs),
                ("toc".to_owned(), chrome.toc),
                ("docs_edit".to_owned(), chrome.edit),
                ("pager".to_owned(), chrome.pager),
            ],
            head: head.filtered(state).await.render(&site),
            ..PageContext::default()
        };
        routes::do_render(state, &theme, TemplateType::Page, &ctx, None).await
    });
    if preview.is_some() {
        return match render.await {
            Ok(html) => private_response(StatusCode::OK, axum::response::Html(html)),
            Err(response) => response,
        };
    }
    if !degraded {
        return routes::respond_cached(state, headers, key, render).await;
    }
    // No edge lifetime read (an option, from the database): the plain policy.
    let served = routes::respond_cached_with_edge(state, headers, key, Some(0), render);
    tokio::time::timeout(HELD_RENDER_TIMEOUT, served)
        .await
        .unwrap_or_else(|_| crate::public::errors::internal_error())
}

/// `response` with `private, no-store` and `X-Robots-Tag: noindex`: a preview is for its reviewer only.
pub(super) fn private_response(status: StatusCode, response: impl IntoResponse) -> Response {
    let mut r = (status, response).into_response();
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(PRIVATE));
    h.insert(
        header::HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex"),
    );
    r
}

/// The cache header of a preview response.
pub(super) const PRIVATE: &str = "private, no-store";

/// The cache header of a public asset: content-addressed, so cached for a year.
const PUBLIC_ASSET: &str = "public, max-age=31536000, immutable";

/// The chrome of a bundled page and its body.
fn chrome_of(
    cache: &Cache,
    map: &ChannelMap,
    product: &str,
    slug: &str,
    bundle_id: &str,
    path: &str,
    page: &Page,
) -> Result<(Chrome, String), vyasa_common::AppError> {
    let channels = map.channels(product);
    let Some(channel) = channels.iter().find(|c| c.slug == slug) else {
        return Err(vyasa_common::AppError::internal_msg(format!(
            "docs channel {product}/{slug} left the map it was resolved in"
        )));
    };
    let sidebar = cache.sidebar(bundle_id, path)?;
    let has_page =
        |id: &str, p: &str| cache.is_unpacked(id) && cache.index(id).is_ok_and(|i| i.has_page(p));
    let chrome = vyasa_core::docs_bundles::chrome(&Context {
        product,
        channel,
        channels,
        path,
        page,
        sidebar: &sidebar,
        has_page: &has_page,
    });
    Ok((chrome, page.html.clone()))
}

/// An asset with `cache_control` ([`PUBLIC_ASSET`], or [`PRIVATE`] for a preview). An SVG gets the media route's
/// sandbox headers.
pub(super) async fn asset_response(file: PathBuf, cache_control: &'static str) -> Response {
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
                HeaderValue::from_static(cache_control),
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
