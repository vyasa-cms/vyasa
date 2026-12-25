//! Public route handlers: home, singles, archives, search, preview.

use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};

use serde::Deserialize;

use vyasa_db::content_models::{MediaRow, PostRow};
use vyasa_db::content_models::{PostStatus, PostType};
use vyasa_db::repo::{MediaRepo, PostFilter, PostsRepo};
use vyasa_themes::{
    cache, keys, CachedPage, Engine, Layout, PageContext, PostCard, RenderRequest, SiteMeta,
    TemplateType, TokenSet,
};

use super::page_meta;
use crate::state::AppState;

/// Public listing page size (option-driven later).
pub const PAGE_SIZE: i64 = 10;

/// A loaded theme bundle ready to render.
pub struct ThemeBundle {
    engine: Engine,
    pub(crate) layout: Layout,
    tokens: TokenSet,
    version: String,
    /// The theme's own CSS and JS, as `<link>`/`<script>` tags.
    ///
    /// Content-addressed like plugin assets, so republishing identical
    /// bytes does not bust a visitor's cache, and the URL changes the
    /// moment they do.
    asset_head: String,
    /// The bodies `asset_head` links, hashed from the same snapshot of the
    /// theme's files, so the route answers exactly what a page names.
    served_assets: Vec<crate::theme_assets::ServedAsset>,
    /// The shared stylesheet and its content-addressed URL. `None` when the
    /// theme overrides a template that prints `base_css` itself: such a
    /// template has no `<link>` for the file, so the rules stay inline.
    shared_css: Option<(String, String)>,
    /// The bundled files with the version their URLs carry on a page, so
    /// fonts and pictures can be cached for good (`asset_urls`). Empty for
    /// a preview bundle: its files live under a versioned path already.
    theme_files: Vec<vyasa_themes::ThemeFileVersion>,
    /// The theme's social card layout with its files loaded: `None` when
    /// the theme declares none, `Some(Err)` with the reason when the
    /// declared one cannot be used (cards stay off, pages still render).
    card: Option<Result<std::sync::Arc<CardSource>, String>>,
}

/// A loaded card layout and the theme identity its keys carry.
pub struct CardSource {
    /// The layout, font and background.
    pub theme: vyasa_core::social_card::CardTheme,
    /// The active theme's name.
    pub theme_name: String,
    /// The active theme's version.
    pub theme_version: i64,
}

type R = Response;

impl ThemeBundle {
    /// The active theme's version: the first part of every render cache key.
    pub(super) fn version(&self) -> &str {
        &self.version
    }
}

/// Builds a bundle from stored documents. Templates are installed as one
/// set, so an override that `include`s a sibling is checked against that
/// sibling — the same atomic rule the package installer applies.
fn bundle_from_docs(
    tokens: &serde_json::Value,
    layout: &serde_json::Value,
    templates: Option<&serde_json::Value>,
    assets: Option<&serde_json::Value>,
    version: String,
    theme_files: Vec<vyasa_themes::ThemeFileVersion>,
) -> Result<ThemeBundle, String> {
    let tokens: TokenSet =
        serde_json::from_value(tokens.clone()).map_err(|e| format!("tokens: {e}"))?;
    let mut engine = Engine::builtin().map_err(|e| e.to_string())?;
    let pairs: Vec<(&str, &str)> = templates
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, src)| src.as_str().map(|src| (name.as_str(), src)))
        .collect();
    engine
        .install_theme_templates(&pairs)
        .map_err(|e| e.to_string())?;
    // A theme template that prints `page.base_css` is a copy of the old
    // base.html and would lose the rules if they moved to a file.
    let overrides_base_css = pairs.iter().any(|(_, src)| src.contains("base_css"));
    let shared_css = (!overrides_base_css).then(|| {
        use sha2::{Digest, Sha256};
        // Font faces from the tokens name bundled files by path.
        let css = vyasa_themes::version_theme_urls(
            &vyasa_themes::shared_css(&tokens),
            &theme_files,
            false,
        );
        let hash = hex::encode(&Sha256::digest(css.as_bytes())[..8]);
        (css, format!("/theme-assets/shared.css?v={hash}"))
    });
    let served_assets = crate::theme_assets::served_assets(assets, &theme_files);
    Ok(ThemeBundle {
        shared_css,
        layout: serde_json::from_value(layout.clone()).map_err(|e| format!("layout: {e}"))?,
        tokens,
        asset_head: crate::theme_assets::head_tags(&served_assets),
        served_assets,
        version,
        engine,
        card: None,
        theme_files,
    })
}

/// The bundle built from the active theme, kept for as long as that theme
/// stays active.
///
/// Building one means fetching the theme's documents, parsing every
/// built-in template into a fresh engine, installing the theme's own
/// templates over them and deserializing the layout and tokens. Every
/// public request did all of that before it so much as looked in the
/// render cache, so a cache hit cost nearly as much as a miss.
///
/// A theme row is never edited in place: a change is a new version, an
/// activation flips the flag. So `(name, version)` identifies a bundle
/// completely, and a request only has to ask the database for those two
/// columns to know whether the bundle it has is the one to serve.
///
/// A bundled file of the active theme can change without a new version
/// (the studio's file routes), and the bundle carries those files'
/// versions; such a change calls [`BundleCache::clear`]. A bundle built
/// from files read before a clear is not kept: `put` only stores it when
/// no clear happened since its build began.
#[derive(Clone, Default)]
pub struct BundleCache(std::sync::Arc<std::sync::Mutex<BundleSlot>>);

#[derive(Default)]
struct BundleSlot {
    bundle: Option<std::sync::Arc<ThemeBundle>>,
    generation: u64,
}

impl BundleCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, BundleSlot> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn get(&self, version: &str) -> Option<std::sync::Arc<ThemeBundle>> {
        self.lock()
            .bundle
            .as_ref()
            .filter(|b| b.version == version)
            .cloned()
    }

    /// The generation a build starting now hands back to [`Self::put`].
    fn generation(&self) -> u64 {
        self.lock().generation
    }

    fn put(&self, generation: u64, bundle: std::sync::Arc<ThemeBundle>) {
        let mut slot = self.lock();
        if slot.generation == generation {
            slot.bundle = Some(bundle);
        }
    }

    /// Drops the cached bundle, and any bundle being built from what was
    /// read before this call.
    pub fn clear(&self) {
        let mut slot = self.lock();
        slot.bundle = None;
        slot.generation = slot.generation.wrapping_add(1);
    }
}

pub(super) async fn load_bundle(state: &AppState) -> Result<std::sync::Arc<ThemeBundle>, R> {
    match active_bundle(state).await? {
        Some(bundle) => Ok(bundle),
        None => Err((StatusCode::SERVICE_UNAVAILABLE, "no theme activated").into_response()),
    }
}

/// The active theme's bundle, `None` when no theme is active.
async fn active_bundle(state: &AppState) -> Result<Option<std::sync::Arc<ThemeBundle>>, R> {
    let identity = match state.themes.active_identity().await {
        Ok(a) => a,
        Err(e) => return Err(internal(e)),
    };
    let Some((name, version)) = identity else {
        return Ok(None);
    };
    let namespace = crate::render_cache::theme_namespace(&name, version);
    if let Some(bundle) = state.theme_bundle.get(&namespace) {
        return Ok(Some(bundle));
    }
    // Two requests arriving on a fresh theme may both build; both results
    // are identical and the second simply replaces the first.
    let generation = state.theme_bundle.generation();
    let active = match state.themes.get_active().await {
        Ok(Some(a)) => a,
        Ok(None) => return Ok(None),
        Err(e) => return Err(internal(e)),
    };
    let theme_files = crate::theme_assets::file_versions(state, active.id)
        .await
        .map_err(internal)?;
    let mut bundle = bundle_from_docs(
        &active.tokens,
        &active.layout,
        active.templates.as_ref(),
        active.assets.as_ref(),
        crate::render_cache::theme_namespace(&active.name, active.version),
        theme_files,
    )
    .map_err(internal)?;
    // A theme that bundles a web app manifest has it linked from every
    // head. Looked up here, once per theme version, never per request.
    // A failed lookup is an error, not a missing manifest: the bundle is
    // cached, and one that silently lacked the link would stay so.
    if let Some(row) = state
        .themes
        .file(active.id, vyasa_themes::package::MANIFEST_PATH)
        .await
        .map_err(internal)?
    {
        use std::fmt::Write as _;
        let hash = row.sha256.get(..16).unwrap_or(&row.sha256);
        let _ = write!(
            bundle.asset_head,
            "\n<link rel=\"manifest\" href=\"/theme-assets/{}?v={hash}\">",
            vyasa_themes::package::MANIFEST_PATH
        );
    }
    bundle.card = load_card(state, &active).await.map_err(internal)?;
    let bundle = std::sync::Arc::new(bundle);
    state.theme_bundle.put(generation, bundle.clone());
    Ok(Some(bundle))
}

/// The active theme's card layout from the cached bundle: `None` when no
/// theme is active or it declares no layout.
///
/// # Errors
/// A failed theme or file lookup.
pub(crate) async fn active_card(
    state: &AppState,
) -> Result<Option<Result<std::sync::Arc<CardSource>, String>>, vyasa_common::AppError> {
    match active_bundle(state).await {
        Ok(bundle) => Ok(bundle.and_then(|b| b.card.clone())),
        Err(_) => Err(vyasa_common::AppError::internal_msg(
            "the active theme could not be loaded",
        )),
    }
}

/// The active theme's card layout with its two files, once per theme
/// version. A layout that cannot be used is `Some(Err)`, never a failed
/// bundle; a failed file lookup is an error, as for the manifest above.
pub(crate) async fn load_card(
    state: &AppState,
    active: &vyasa_db::repo::themes::ThemeRow,
) -> Result<Option<Result<std::sync::Arc<CardSource>, String>>, vyasa_common::AppError> {
    let Some(section) = active
        .assets
        .as_ref()
        .and_then(|a| a.get(vyasa_themes::package::SOCIAL_CARD_KEY))
    else {
        return Ok(None);
    };
    let mut files = std::collections::HashMap::new();
    for key in ["background", "font"] {
        if let Some(path) = section.get(key).and_then(serde_json::Value::as_str) {
            if let Some(row) = state.themes.file(active.id, path).await? {
                files.insert(path.to_owned(), row.bytes);
            }
        }
    }
    let loaded = vyasa_themes::package::load_social_card(section, |path| files.get(path).cloned())
        .map(|theme| {
            std::sync::Arc::new(CardSource {
                theme,
                theme_name: active.name.clone(),
                theme_version: i64::from(active.version),
            })
        });
    if let Err(e) = &loaded {
        tracing::warn!("social cards stay off for theme {}: {e}", active.name);
    }
    Ok(Some(loaded))
}

pub(super) fn internal(e: impl std::fmt::Display) -> R {
    tracing::error!("public render failed: {e}");
    crate::public::errors::internal_error()
}

fn not_found() -> R {
    crate::public::errors::not_found()
}

/// The 404 a visitor should see: rendered through the active theme.
pub(crate) async fn missing(state: &AppState) -> R {
    crate::public::errors::not_found_themed(state).await
}

/// Site identity from options, with safe defaults.
async fn site_meta(state: &AppState, bundle: &ThemeBundle) -> SiteMeta {
    let asset_head = bundle.asset_head.as_str();
    let base_css_href = bundle.shared_css.as_ref().map(|(_, href)| href.clone());
    let theme_files = bundle.theme_files.clone();
    let custom_css = custom_css_link(state).await;
    match state.options_service.site_identity().await {
        Ok(identity) => SiteMeta {
            asset_head: asset_head.to_owned(),
            base_css_href,
            theme_files,
            custom_css,
            name: if identity.title.is_empty() {
                "Vyasa".to_owned()
            } else {
                identity.title
            },
            tagline: identity.tagline,
            lang: "en".to_owned(),
            logo_url: identity
                .logo_media_id
                .map(|id| format!("/api/v1/media/{id}/raw")),
            footer_credit: identity.footer_credit,
            color_scheme: identity.color_scheme,
        },
        Err(_) => SiteMeta {
            asset_head: asset_head.to_owned(),
            base_css_href,
            theme_files,
            custom_css,
            ..SiteMeta::default()
        },
    }
}

/// The version `/custom.css?v=` carries: a hash of what the route serves
/// for the stored stylesheet, `None` when the site has none. Hashing the
/// served bytes, not the stored ones, gives a new URL when a release
/// changes how the rules are namespaced or sanitized, so no browser or CDN
/// keeps the old output for a year.
fn custom_css_version(css: &str) -> Option<String> {
    (!css.trim().is_empty()).then(|| served_css_version(&vyasa_themes::namespace_custom_css(css)))
}

/// The hash of the custom stylesheet's served bytes.
fn served_css_version(served: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(served.as_bytes())[..8])
}

/// How pages link the custom stylesheet. An empty one is not linked at
/// all: the request was render-blocking on every page for a file that
/// holds a comment. A stored one is linked by its hash, so the browser
/// keeps it until it changes; saving it purges every cached page, so no
/// page keeps linking an old hash. A failed read keeps the plain link,
/// which still loads whatever the route serves.
async fn custom_css_link(state: &AppState) -> vyasa_themes::CustomCssLink {
    match state.options_service.custom_css().await {
        Ok(css) => custom_css_version(&css).map_or(
            vyasa_themes::CustomCssLink::Omit,
            vyasa_themes::CustomCssLink::Versioned,
        ),
        Err(_) => vyasa_themes::CustomCssLink::Plain,
    }
}

/// Post cards for a listing: real author names, the site's date format,
/// and an excerpt derived from the entry when the author left it blank.
///
/// The excerpt is escaped here because the index template renders it
/// unescaped (a stored excerpt may legitimately contain emphasis, but it
/// is author-supplied text and must not be able to close a tag).
async fn cards(state: &AppState, site: &page_meta::SiteContext, rows: &[PostRow]) -> Vec<PostCard> {
    let authors = page_meta::author_names(state, rows).await;
    // Titles and excerpts pass through the named filter points, so a
    // plugin can badge, translate or rewrite them wherever they appear
    // rather than only on the single-post page.
    //
    // Filtered a column at a time, not a row at a time: a plugin that
    // batches sees all ten titles in one sandbox call instead of ten, and
    // a plugin that declared no interest in the point is not called at
    // all. Per-card calls measured about 2.5 ms each — most of a listing
    // render.
    let titles = crate::plugin_hooks::filter_many(
        state,
        crate::plugin_hooks::filters::POST_TITLE,
        rows.iter().map(|p| p.title.clone()).collect(),
    )
    .await;
    let excerpts = crate::plugin_hooks::filter_many(
        state,
        crate::plugin_hooks::filters::EXCERPT,
        rows.iter().map(page_meta::excerpt_for).collect(),
    )
    .await;
    // Each card carries its entry's field values for display, so an
    // archive template can show `p.fields.price`. Definitions are read
    // once per type, and every reference on the page in one query each.
    let mut defs = crate::entry_fields::Definitions::default();
    for p in rows {
        defs.of(&state.pool, p.post_type).await;
    }
    let items: Vec<(&[vyasa_core::content::FieldDef], &serde_json::Value)> = rows
        .iter()
        .map(|p| (defs.cached(p.post_type), &p.meta))
        .collect();
    let resolved =
        crate::entry_fields::Resolved::load(&state.plugin_surface, &state.pool, &items).await;
    let fields: Vec<serde_json::Map<String, serde_json::Value>> = items
        .iter()
        .map(|(d, meta)| resolved.render(&site.permalinks, d, meta))
        .collect();
    let images = card_images(state, rows).await;
    let mut terms = card_terms(state, rows).await;
    rows.iter()
        .zip(titles)
        .zip(excerpts)
        .zip(fields)
        .zip(images)
        .map(|((((p, title), excerpt), fields), image)| {
            let when = p.published_at.unwrap_or(p.created_at);
            PostCard {
                title,
                url: site.permalinks.path_for(p),
                excerpt: escape_text(&excerpt),
                snippet: String::new(),
                author: authors.get(&p.author_id).cloned().unwrap_or_default(),
                date: site.date(when),
                fields,
                iso_date: when.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                image,
                sticky: p.sticky,
                terms: terms.remove(&p.id).unwrap_or_default(),
            }
        })
        .collect()
}

/// How many related entries an entry's page shows.
pub(crate) const RELATED_ON_ENTRY: u32 = 3;

/// Whether an entry's page links to its neighbours and related entries:
/// an entry of a flat type that has listings (posts and flat custom types).
/// Pages, reusable blocks and hierarchical types (whose tree gives the
/// order) do not.
pub(crate) fn shows_reading_links(post_type: PostType) -> bool {
    !matches!(post_type, PostType::Page | PostType::Block) && !post_type.is_hierarchical()
}

/// The newer and older neighbours and the related entries an entry's page
/// links to, as cards. A failed lookup leaves that part out.
async fn reading_on(
    state: &AppState,
    site: &page_meta::SiteContext,
    post: &PostRow,
) -> (Option<PostCard>, Option<PostCard>, Vec<PostCard>) {
    if !shows_reading_links(post.post_type) {
        return (None, None, Vec::new());
    }
    let repo = vyasa_db::repo::PostsRepo::new(state.pool.clone());
    let (newer, older) = repo.neighbours(post).await.unwrap_or_default();
    let related = repo
        .related_by_terms(post, RELATED_ON_ENTRY)
        .await
        .unwrap_or_default();
    let (has_newer, has_older) = (newer.is_some(), older.is_some());
    let rows: Vec<PostRow> = newer.into_iter().chain(older).chain(related).collect();
    let mut all = cards(state, site, &rows).await.into_iter();
    let newer = if has_newer { all.next() } else { None };
    let older = if has_older { all.next() } else { None };
    (newer, older, all.collect())
}

/// Each row's categories and tags (by taxonomy, then name), in one query
/// for the whole listing. A failed lookup leaves the cards without terms.
async fn card_terms(
    state: &AppState,
    rows: &[PostRow],
) -> std::collections::HashMap<i64, Vec<vyasa_themes::TermLink>> {
    let ids: Vec<i64> = rows.iter().map(|p| p.id).collect();
    let mut out: std::collections::HashMap<i64, Vec<vyasa_themes::TermLink>> =
        std::collections::HashMap::new();
    for (post_id, term) in vyasa_db::repo::TermsRepo::new(state.pool.clone())
        .terms_for_posts(&ids)
        .await
        .unwrap_or_default()
    {
        let taxonomy = term.taxonomy.as_str();
        out.entry(post_id)
            .or_default()
            .push(vyasa_themes::TermLink {
                name: term.name,
                url: format!("/{taxonomy}/{}", term.slug),
                taxonomy: taxonomy.to_owned(),
            });
    }
    out
}

/// The categories filing a published entry of `post_type`, for a listing's
/// category bar. A failed lookup gives none.
async fn category_counts(state: &AppState, post_type: &str) -> Vec<vyasa_themes::TermCount> {
    vyasa_db::repo::TermsRepo::new(state.pool.clone())
        .published_counts(vyasa_db::content_models::Taxonomy::Category, post_type)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|t| vyasa_themes::TermCount {
            url: format!("/category/{}", t.term.slug),
            name: t.term.name,
            count: t.post_count,
        })
        .collect()
}

/// The media id in an entry's `meta.featured_media_id` (a decimal string,
/// or a number from an older writer).
fn featured_media_id(meta: &serde_json::Value) -> Option<i64> {
    match meta.get("featured_media_id")? {
        serde_json::Value::String(s) => s.trim().parse().ok(),
        serde_json::Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Each row's featured image for its card, in one query for the whole
/// listing. An id naming a trashed or missing item, or something that is
/// not an image, gives no picture.
async fn card_images(state: &AppState, rows: &[PostRow]) -> Vec<Option<vyasa_themes::CardImage>> {
    let mut ids: Vec<i64> = rows
        .iter()
        .filter_map(|p| featured_media_id(&p.meta))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let media: std::collections::HashMap<i64, MediaRow> = MediaRepo::new(state.pool.clone())
        .get_many_live(&ids)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|m| (m.id, m))
        .collect();
    rows.iter()
        .map(|p| {
            featured_media_id(&p.meta)
                .and_then(|id| media.get(&id))
                .filter(|m| m.mime.starts_with("image/"))
                .map(card_image)
        })
        .collect()
}

/// A card picture: the medium rendition (768 px wide) when the upload has
/// one, the original otherwise, with the size of what the URL serves so a
/// template can reserve the space before it loads.
fn card_image(m: &MediaRow) -> vyasa_themes::CardImage {
    let width = m
        .width
        .and_then(|w| u32::try_from(w).ok())
        .filter(|w| *w > 0);
    let height = m
        .height
        .and_then(|h| u32::try_from(h).ok())
        .filter(|h| *h > 0);
    let medium = m
        .derivatives
        .get("medium")
        .and_then(|d| d.get("width"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|w| u32::try_from(w).ok())
        .filter(|w| *w > 0);
    let srcset = card_srcset(m);
    let (url, width, height) = match medium {
        Some(mw) => {
            // The rendition keeps the original's aspect ratio.
            let mh = width.zip(height).and_then(|(w, h)| {
                u32::try_from((u64::from(h) * u64::from(mw) + u64::from(w) / 2) / u64::from(w)).ok()
            });
            (
                format!("/api/v1/media/{}/raw?variant=medium", m.id),
                Some(mw),
                mh,
            )
        }
        None => (format!("/api/v1/media/{}/raw", m.id), width, height),
    };
    let sizes = if srcset.is_empty() {
        String::new()
    } else {
        vyasa_themes::CARD_IMAGE_SIZES.to_owned()
    };
    vyasa_themes::CardImage {
        url,
        width,
        height,
        alt: m.alt.clone().unwrap_or_default(),
        blurhash: m.blurhash.clone(),
        srcset,
        sizes,
    }
}

/// The widest picture a card's `srcset` offers: the medium rendition.
///
/// A card is at most 366 CSS pixels wide ([`vyasa_themes::CARD_IMAGE_SIZES`]),
/// so 768 px covers a desktop card at twice its density. A phone shows a
/// card at full width and, at a density of 2 or 3, would pick a 1,280 px
/// rendition if one were offered: heavier than the single 768 px `src`
/// every card sent before. Capping keeps a card picture at most what it
/// was, and lets a small or low-density screen take the 320 px one.
const CARD_MAX_WIDTH: u32 = 768;

/// A card picture's `srcset`: the renditions the upload really has, no
/// wider than [`CARD_MAX_WIDTH`], smallest first, then the original when
/// it is wider than all of them and still no wider than the cap. Built from
/// the stored derivatives, never from the fixed size names, so each `w`
/// is the width the URL serves (an upload narrower than a size, an SVG or
/// GIF, or a rendition still being made has none of that name). Empty
/// with fewer than two candidates: there is nothing to choose.
pub(crate) fn card_srcset(m: &MediaRow) -> String {
    media_srcset(m, CARD_MAX_WIDTH)
}

/// Widest derivative width used for in-body figures and galleries, taken
/// from [`vyasa_core::media::derivatives::SIZES`] so huge originals are never
/// offered as `srcset` candidates.
fn figure_max_width() -> u32 {
    vyasa_core::media::derivatives::SIZES
        .iter()
        .map(|(_, w)| *w)
        .max()
        .unwrap_or(1280)
}

/// Builds a `srcset` string from real derivatives up to `max_width`,
/// smallest first, then the original when it is wider than all derivatives
/// and still no wider than `max_width`.
pub(crate) fn media_srcset(m: &MediaRow, max_width: u32) -> String {
    let original_width = m
        .width
        .and_then(|w| u32::try_from(w).ok())
        .filter(|w| *w > 0);
    let mut candidates: Vec<(u32, String)> = vyasa_core::media::derivatives::SIZES
        .iter()
        .filter_map(|(name, _)| {
            let w = m
                .derivatives
                .get(*name)?
                .get("width")?
                .as_u64()
                .and_then(|w| u32::try_from(w).ok())
                .filter(|w| *w > 0 && *w <= max_width)?;
            Some((w, format!("/api/v1/media/{}/raw?variant={name}", m.id)))
        })
        .collect();
    candidates.sort_by_key(|(w, _)| *w);
    candidates.dedup_by_key(|(w, _)| *w);
    if let Some(w) = original_width.filter(|w| *w <= max_width) {
        if candidates.last().is_none_or(|(widest, _)| w > *widest) {
            candidates.push((w, format!("/api/v1/media/{}/raw", m.id)));
        }
    }
    if candidates.len() < 2 {
        return String::new();
    }
    candidates
        .iter()
        .map(|(w, url)| format!("{url} {w}w"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn push_media_library_id(attrs: &serde_json::Value, ids: &mut Vec<i64>) {
    let Some(src) = vyasa_themes::renderer::blocks::media_src_of(attrs) else {
        return;
    };
    let Some(id_str) = src
        .strip_prefix("/api/v1/media/")
        .and_then(|rest| rest.strip_suffix("/raw"))
    else {
        return;
    };
    if !id_str.is_empty() && id_str.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(id) = id_str.parse::<i64>() {
            ids.push(id);
        }
    }
}

fn collect_block_media_ids(blocks: &[vyasa_core::block::Block], ids: &mut Vec<i64>) {
    use vyasa_core::block::BlockKind;
    for block in blocks {
        match block.kind {
            BlockKind::Image => push_media_library_id(&block.attrs, ids),
            BlockKind::Gallery => {
                if let Some(items) = block
                    .attrs
                    .get("items")
                    .and_then(serde_json::Value::as_array)
                {
                    for item in items {
                        push_media_library_id(item, ids);
                    }
                }
            }
            _ => {}
        }
        collect_block_media_ids(&block.children, ids);
    }
}

/// Whether entries of post type `post_type` are documentation pages that
/// receive GitHub-style heading slug ids alongside `vy-h-N` anchors.
pub(crate) fn is_docs_post_type(post_type: &str) -> bool {
    post_type == "doc"
}

async fn render_post_blocks(
    state: &AppState,
    post_type: PostType,
    blocks: &[vyasa_core::block::Block],
) -> Result<String, vyasa_themes::RenderError> {
    let options = vyasa_themes::RenderOptions {
        heading_slug_ids: is_docs_post_type(post_type.as_str()),
    };
    crate::public::cacheable::note_timed_text(blocks);
    let mut ids = Vec::new();
    collect_block_media_ids(blocks, &mut ids);
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return vyasa_themes::render_blocks_with_options(blocks, options);
    }
    let Ok(rows) = vyasa_db::repo::MediaRepo::new(state.pool.clone())
        .get_many_live(&ids)
        .await
    else {
        return vyasa_themes::render_blocks_with_options(blocks, options);
    };
    let cap = figure_max_width();
    let media: std::collections::HashMap<u64, String> = rows
        .into_iter()
        .filter_map(|m| Some((u64::try_from(m.id).ok()?, media_srcset(&m, cap))))
        .collect();
    vyasa_themes::render_blocks_with_media_options(blocks, &media, options)
}

/// The `entry` object a single template reads: id, title, type and the
/// display form of its field values.
async fn entry_context(state: &AppState, post: &PostRow) -> serde_json::Value {
    let pattern = crate::permalinks::pattern(state).await;
    let mut defs = crate::entry_fields::Definitions::default();
    let fields = crate::entry_fields::render_values(
        &state.plugin_surface,
        &state.pool,
        &pattern,
        defs.of(&state.pool, post.post_type).await,
        &post.meta,
    )
    .await;
    serde_json::json!({
        "id": post.id.to_string(),
        "title": post.title,
        "type": post.post_type.as_str(),
        "fields": fields,
    })
}

/// Percent-encodes a query-string value.
fn urlencode(raw: &str) -> String {
    raw.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b' ' => String::from("+"),
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Escapes text destined for a template that renders it unescaped.
fn escape_text(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// How a public page may be cached by a browser or a CDN.
///
/// `max-age=0, must-revalidate` with an ETag is the honest setting for a
/// CMS: a visitor revalidates and gets a 304 with no body, so the bytes
/// are saved without anyone serving content that has since changed. There
/// was no `Cache-Control` at all before, which meant every visit
/// re-downloaded the whole page and no CDN would hold anything.
///
/// An operator who wants edge caching sets `s-maxage` at the CDN, where
/// they also control purging.
const HTML_CACHE_CONTROL: &str = "public, max-age=0, must-revalidate";

/// The same, plus an edge lifetime when the site has one configured.
///
/// `s-maxage` applies to shared caches only, so a browser still
/// revalidates while a CDN may serve from its own copy — which is the
/// whole point: a 4 ms origin render becomes a 0 ms edge hit. Safe only
/// because a publish purges the edge; with no purger configured the
/// option defaults to zero and this returns the plain policy.
///
/// Nothing purges the edge when a timed block opens or closes, so a page
/// that shows one is not served from there past `changes_at`, stale or not.
fn cache_control_for(
    edge_seconds: u64,
    changes_at: Option<chrono::DateTime<chrono::Utc>>,
) -> String {
    let left = changes_at.map_or(u64::MAX, |at| {
        u64::try_from((at - chrono::Utc::now()).num_seconds()).unwrap_or(0)
    });
    let stale_seconds = edge_seconds.saturating_mul(10).min(86_400);
    let edge_seconds = edge_seconds.min(left);
    if edge_seconds == 0 {
        return HTML_CACHE_CONTROL.to_owned();
    }
    // `stale-while-revalidate` lets the edge answer instantly from a copy
    // it is already replacing, so a purge costs one slow request rather
    // than a thundering herd.
    format!(
        "{HTML_CACHE_CONTROL}, s-maxage={edge_seconds}, stale-while-revalidate={}",
        stale_seconds.min(left - edge_seconds)
    )
}

/// The policy for a page that belongs to one visitor.
///
/// A password-protected post is unlocked by a cookie. Serving the unlocked
/// body under the shared policy above told every cache between here and
/// the visitor that it could keep the body and hand it to the next person
/// — who had no cookie and had never seen the password. With
/// `edge_cache_seconds` set, a CDN would do exactly that for up to a day.
/// `no-store` forbids keeping it; `Vary: Cookie` says why.
const PRIVATE_CACHE_CONTROL: &str = "private, no-store";

/// Renders a page that must never be stored or shared.
///
/// Does not touch the render cache, in either direction: a page that
/// differs by cookie has no key that is safe to look up.
async fn respond_private(render: impl std::future::Future<Output = Result<String, R>>) -> R {
    match render.await {
        Ok(html) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, PRIVATE_CACHE_CONTROL),
                (header::VARY, "Cookie"),
            ],
            html,
        )
            .into_response(),
        Err(resp) => resp,
    }
}

/// Wraps rendered HTML with the headers every public page carries.
fn html_response(page: &CachedPage, cache_control: &str) -> R {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, cache_control),
            (header::ETAG, page.etag.as_str()),
        ],
        page.html.clone(),
    )
        .into_response()
}

pub(super) async fn respond_cached(
    state: &AppState,
    headers: &HeaderMap,
    key: Option<String>,
    render: impl std::future::Future<Output = Result<String, R>>,
) -> R {
    Box::pin(respond_cached_with_edge(state, headers, key, None, render)).await
}

/// [`respond_cached`] with the edge lifetime given (`Some`), or read from the site's options (`None`). A docs
/// page served while the database is down gives `Some(0)`, so a render cache hit reads nothing from it.
pub(super) async fn respond_cached_with_edge(
    state: &AppState,
    headers: &HeaderMap,
    key: Option<String>,
    edge_seconds: Option<u64>,
    render: impl std::future::Future<Output = Result<String, R>>,
) -> R {
    // The canonical URL falls back to the request's own origin when the
    // site has not been told its address, so a page genuinely differs by
    // host. Keying on it means a forged `Host` gets its own entry instead
    // of poisoning the one every other visitor is served.
    //
    // Appended, not prefixed: purges match on a `t{version}:single:` style
    // prefix, so putting the origin in front silently stopped every
    // invalidation — approving a comment left the old page in the cache.
    //
    // The plugin-surface epoch rides along for the same reason it exists:
    // enabling a plugin changes what a page may contain, so old entries
    // should become unreachable. Keying on it beats purging everything,
    // which threw away every page including the ones no plugin touches.
    let epoch = state
        .surface_epoch
        .load(std::sync::atomic::Ordering::Relaxed);
    let key = key.map(|k| {
        format!(
            "{k}|{}|e{epoch}",
            crate::feeds::origin_from_headers(headers)
        )
    });
    let edge_seconds = match edge_seconds {
        Some(s) => s,
        None => state
            .options_service
            .edge_cache_seconds()
            .await
            .unwrap_or(0),
    };
    // No render cache is no reason to lose conditional requests: the page is
    // ETagged either way.
    let cached = key.as_deref().zip(state.render_cache.as_ref());
    if let Some(page) = cached.and_then(|(key, cache_svc)| cache_svc.get(key)) {
        let cache_control = cache_control_for(edge_seconds, page.changes_at);
        return etag_response(headers, &page, &cache_control);
    }
    let (rendered, changes_at) = crate::public::cacheable::noting_timed_text(render).await;
    match rendered {
        Ok(html) => {
            let page = CachedPage::new(html).changing_at(changes_at);
            if let Some((key, cache_svc)) = cached {
                cache_svc.insert(key, page.clone());
            }
            html_response(&page, &cache_control_for(edge_seconds, changes_at))
        }
        Err(resp) => resp,
    }
}

fn etag_response(headers: &HeaderMap, page: &CachedPage, cache_control: &str) -> R {
    match cache::evaluate_if_none_match(
        headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok()),
        &page.etag,
    ) {
        // The revalidation policy travels with the 304 too, or a browser
        // that got one has nothing telling it to revalidate next time.
        cache::ConditionalGet::NotModified => (
            StatusCode::NOT_MODIFIED,
            [
                (header::CACHE_CONTROL, cache_control),
                (header::ETAG, page.etag.as_str()),
            ],
        )
            .into_response(),
        cache::ConditionalGet::Fresh(_) => html_response(page, cache_control),
    }
}

#[derive(Deserialize, Default)]
pub struct ListParams {
    #[serde(rename = "s", default)]
    pub search: Option<String>,
    #[serde(default)]
    pub page: Option<u32>,
    /// Search scope: only this post type (`/search?type=doc`).
    #[serde(rename = "type", default)]
    pub post_type: Option<String>,
    /// Search scope: only entries filed under this `taxonomy:slug`.
    #[serde(default)]
    pub term: Option<String>,
}

/// `GET /` — home index with pagination and basic search (`?s=`).
pub async fn home(
    State(state): State<AppState>,
    Query(q): Query<ListParams>,
    headers: HeaderMap,
) -> R {
    let state_ref = &state;
    let Ok(bundle) = load_bundle(state_ref).await else {
        return crate::public::errors::internal_error();
    };
    let origin = crate::feeds::origin_from_headers(&headers);
    let site = page_meta::SiteContext::load(state_ref, &origin).await;
    let page_no = q.page.unwrap_or(1).max(1);
    let search_term = q.search.clone().filter(|s| !s.is_empty());
    let key = if search_term.is_some() || page_no > 1 {
        keys::home_page(
            &bundle.version,
            page_no,
            search_term.as_deref().unwrap_or(""),
        )
    } else {
        keys::home(&bundle.version)
    };
    // Paginated/search/filter index variants (`/?page=N`, `/?s=...`, `/?s=`) are not
    // purged individually at the edge on post events (base purges target `/`),
    // so omit `s-maxage` while keeping `/` itself edge-cached.
    let edge_seconds =
        (q.page.is_some() || q.search.is_some() || q.post_type.is_some() || q.term.is_some())
            .then_some(0);
    // Boxed: the render future is too large to hold inline.
    Box::pin(respond_cached_with_edge(
        state_ref,
        &headers,
        Some(key),
        edge_seconds,
        async move {
            let per_page = u32::try_from(site.per_page).unwrap_or(10);
            let filter = PostFilter {
                status: Some(PostStatus::Published),
                search: search_term.clone(),
                // One extra row answers "is there a next page?" without a
                // second COUNT query — and without offering an "Older" link
                // that leads to an empty listing.
                limit: per_page + 1,
                offset: (page_no - 1).saturating_mul(per_page),
                sticky_first: true,
                readable_types: crate::policy::readable_custom_types(state_ref, None).await,
                ..PostFilter::default()
            };
            let mut rows = state_ref.posts.list(&filter).await.map_err(internal)?;
            let has_more = rows.len() > per_page as usize;
            rows.truncate(per_page as usize);
            let query = search_term
                .as_deref()
                .map_or_else(String::new, |t| format!("&s={}", urlencode(t)));
            let page_ctx = PageContext {
                title: "Home".into(),
                posts: cards(state_ref, &site, &rows).await,
                pagination_page: page_no,
                pagination_next: has_more.then(|| format!("/?page={}{query}", page_no + 1)),
                pagination_prev: (page_no > 1).then(|| format!("/?page={}{query}", page_no - 1)),
                head: page_meta::Head::page("/", &site.title, &site.tagline)
                    .filtered(state_ref)
                    .await
                    .render(&site),
                ..PageContext::default()
            };
            do_render(state_ref, &bundle, TemplateType::Index, &page_ctx, None).await
        },
    ))
    .await
}

/// The page with its titles passed through their named filter points, or
/// `None` when no plugin changed anything.
///
/// Shared by both render paths on purpose. `<title>` renders `page.title`
/// while `Head` only feeds `og:title`, so filtering the head alone left
/// the browser tab and the search result untouched — and there are *two*
/// renderers, so filtering in one of them left out the entry page, which
/// is the page that matters most. One helper, both callers.
///
/// Returning `None` for "unchanged" keeps the common path allocation-free:
/// with no plugin installed the filters return their input and this costs
/// two string comparisons.
async fn filtered_page(state: &AppState, page: &PageContext) -> Option<PageContext> {
    use crate::plugin_hooks::{filter, filters};

    let title = filter(state, filters::SEO_TITLE, page.title.clone()).await;
    let post_title = match &page.post_title {
        Some(raw) => Some(filter(state, filters::POST_TITLE, raw.clone()).await),
        None => None,
    };
    if title == page.title && post_title == page.post_title {
        return None;
    }
    Some(PageContext {
        title,
        post_title,
        ..page.clone()
    })
}

pub(super) async fn do_render(
    state: &AppState,
    bundle: &ThemeBundle,
    template: TemplateType,
    page: &PageContext,
    post_id: Option<i64>,
) -> Result<String, R> {
    render_raw(state, bundle, template, page, post_id, false, None)
        .await
        .map_err(internal)
}

/// The render itself, with the failure as a message: the public routes
/// turn it into a 500, previews show it to the author.
///
/// `editor` marks studio previews (canvas editing markers); every public
/// route passes `false` through [`do_render`].
async fn render_raw(
    state: &AppState,
    bundle: &ThemeBundle,
    template: TemplateType,
    page: &PageContext,
    post_id: Option<i64>,
    editor: bool,
    content_blocks: Option<&[vyasa_core::block::Block]>,
) -> Result<String, String> {
    let site = site_meta(state, bundle).await;
    let owned = filtered_page(state, page).await;
    let page = owned.as_ref().unwrap_or(page);
    let registry = crate::plugin_sections::registry_with_plugins(state).await;
    let html = vyasa_themes::render_page(RenderRequest {
        engine: &bundle.engine,
        layout: &bundle.layout,
        registry: &registry,
        tokens: &bundle.tokens,
        template,
        site: &site,
        page,
        post_id,
        queries: state.content_queries.as_ref(),
        content_blocks,
        reply_to: None,
        editor,
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(finish_page(state, html).await)
}

/// The last steps of every themed page: plugins' page filters, then only
/// the plugin stylesheets the page uses (after the filters, which may add
/// a plugin's markup).
async fn finish_page(state: &AppState, html: String) -> String {
    crate::plugin_css::scope(state, filter_page_html(state, html).await).await
}

/// `page-html` filter stage (phase 33): chained through registered
/// plugins before caching.
async fn filter_page_html(state: &AppState, html: String) -> String {
    filter_through_plugins(state, vyasa_plugins::hooks::HookPoint::PageHtml, html).await
}

/// Runs `content` through every plugin registered on `hook`.
///
/// `PageHtml` was the only stage with a call site; `CommentBody`,
/// `FeedItem` and `SeoTitle` existed in the contract, were advertised to
/// plugin authors, and were dispatched from nowhere.
pub async fn filter_through_plugins(
    state: &AppState,
    hook: vyasa_plugins::hooks::HookPoint,
    content: String,
) -> String {
    if state.hook_registry.is_empty(hook).await {
        return content;
    }
    state
        .hook_registry
        .dispatch_filter(
            hook,
            content,
            &FilterBridge { state },
            &DegradedBridge { state },
        )
        .await
}

/// Bridges [`AppState`] into the plugin-side filter executor trait.
struct FilterBridge<'a> {
    state: &'a AppState,
}

impl vyasa_plugins::hooks::FilterExecutor for FilterBridge<'_> {
    fn invoke(
        &self,
        plugin_id: i64,
        hook: vyasa_plugins::hooks::HookPoint,
        content: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>> {
        // SeoTitle reuses the content stage (no dedicated WIT variant v1).
        let stage = match hook {
            vyasa_plugins::hooks::HookPoint::PageHtml => vyasa_plugins::host::FilterStage::PageHtml,
            vyasa_plugins::hooks::HookPoint::FeedItem => vyasa_plugins::host::FilterStage::FeedItem,
            vyasa_plugins::hooks::HookPoint::CommentBody => {
                vyasa_plugins::host::FilterStage::CommentBody
            }
            // Content, SeoTitle and AuthChallenge all ride the content
            // stage: WIT v1 has no dedicated variant for them, and the
            // payload itself carries the discriminator.
            vyasa_plugins::hooks::HookPoint::Content
            | vyasa_plugins::hooks::HookPoint::SeoTitle
            | vyasa_plugins::hooks::HookPoint::AuthChallenge => {
                vyasa_plugins::host::FilterStage::Content
            }
        };
        let broker = std::sync::Arc::clone(&self.state.broker);
        let dest = self.state.pool.clone();
        let host = std::sync::Arc::clone(&self.state.plugin_host);
        Box::pin(async move {
            let env = vyasa_plugins::host::HostEnv::background(broker, dest);
            match host.invoke_filter(plugin_id, stage, content, &env).await {
                vyasa_plugins::host::InvokeOutcome::Ok(html) => Ok(html),
                vyasa_plugins::host::InvokeOutcome::Failed(reason) => Err(reason),
            }
        })
    }
}

/// Bridges degraded-plugin notifications to DB status updates.
struct DegradedBridge<'a> {
    state: &'a AppState,
}

impl vyasa_plugins::hooks::DegradedSink for DegradedBridge<'_> {
    fn mark_degraded(&self, plugin_id: i64, reason: &str) {
        let repo = vyasa_db::repo::PluginsRepo::new(self.state.pool.clone());
        let reason = reason.to_owned();
        tokio::spawn(async move {
            repo.set_status(plugin_id, "degraded").await.ok();
            tracing::warn!(plugin_id, "plugin marked degraded: {reason}");
        });
    }
}

/// Query values a single entry reads: the comment outcome and the
/// comment being replied to.
#[derive(Deserialize, Default)]
pub struct EntryParams {
    /// Outcome of a just-posted comment (`published`/`pending`/`rejected`).
    #[serde(default)]
    pub comment: Option<String>,
    /// Comment being replied to, so the form nests under it.
    #[serde(default)]
    pub reply_to: Option<i64>,
    /// Listing page, when this path turns out to be a post-type archive.
    #[serde(default)]
    pub page: Option<u32>,
    /// Search text, when this path turns out to be a hierarchical type's
    /// `search` address (redirected to the site search).
    #[serde(default)]
    pub q: Option<String>,
    /// A `taxonomy:term` scope for the same redirect.
    #[serde(default)]
    pub term: Option<String>,
}

/// Shared single-post/page implementation.
#[allow(clippy::too_many_lines)]
pub(super) async fn single_impl(
    state: AppState,
    t: PostType,
    slug: String,
    headers: HeaderMap,
    params: EntryParams,
) -> R {
    let Ok(post) = state.posts.get_by_slug(t, &slug).await else {
        return missing(&state).await;
    };
    Box::pin(render_single(state, post, headers, params)).await
}

/// Renders an entry already looked up, by slug or by path.
#[allow(clippy::too_many_lines)]
pub(super) async fn render_single(
    state: AppState,
    post: PostRow,
    headers: HeaderMap,
    params: EntryParams,
) -> R {
    let Ok(bundle) = load_bundle(&state).await else {
        return crate::public::errors::internal_error();
    };
    // Public visibility: drafts/scheduled/trashed are 404 here; previews go
    // through the signed /preview route.
    if !matches!(post.status, PostStatus::Published) {
        return missing(&state).await;
    }

    // Password gate for protected posts.
    let protected = post.password_hash.is_some();
    if protected && !unlocked_by_cookie(&state, &headers, post.id) {
        return password_form(post.id);
    }

    // A page carrying a personal notice, or a form pre-filled for a
    // reply, is specific to this visitor: never cache it.
    // A later page of a paginated listing is not the entry's cached page.
    let cacheable = params.comment.is_none() && params.reply_to.is_none() && params.page.is_none();
    let key = cacheable.then(|| {
        keys::single(
            &bundle.version,
            post.path.as_deref().unwrap_or(&post.slug),
            post.updated_at.timestamp_millis(),
        )
    });
    let state_ref = &state;
    let origin = crate::feeds::origin_from_headers(&headers);
    let render = async move {
        let mut doc: vyasa_core::BlockDocument = serde_json::from_value(post.content.clone())
            .unwrap_or_else(|_| vyasa_core::BlockDocument::new(Vec::new()));
        crate::plugin_blocks::resolve(state_ref, &mut doc.blocks).await;
        crate::patterns::resolve(state_ref, &mut doc.blocks).await;
        crate::forms::resolve(state_ref, &mut doc.blocks).await;
        let content_html = render_post_blocks(state_ref, post.post_type, &doc.blocks)
            .await
            .map_err(internal)?;
        // `content` runs on the entry body before the template wraps it.
        // Nothing was ever registered on this stage, so post-published
        // and post-updated actions — addressed to the same audience —
        // reached no plugin either.
        let content_html = filter_through_plugins(
            state_ref,
            vyasa_plugins::hooks::HookPoint::Content,
            content_html,
        )
        .await;
        // Starter themes disagree on the post-body slot id (`body` vs
        // `content`); inject under both names so any theme's `post-content`
        // placeholder is replaced. `body` is the blog/portfolio default,
        // `content` is the docs default.
        let site = page_meta::SiteContext::load(state_ref, &origin).await;
        let published = post.published_at.unwrap_or(post.created_at);
        let author = page_meta::author_names(state_ref, std::slice::from_ref(&post))
            .await
            .get(&post.author_id)
            .cloned();
        let path = site.permalinks.path_for(&post);
        let breadcrumbs = breadcrumbs_for(state_ref, &site, &post, &path).await;
        // The same decision the `/_card/` route makes, through `card_for`.
        let card = match crate::social_card::cards_enabled(state_ref).await {
            Some(on) => {
                crate::social_card::card_for(&on, state_ref, &post, &breadcrumbs, &site.title).await
            }
            None => None,
        };
        let notice = params
            .comment
            .as_deref()
            .and_then(crate::public::comment_form::Outcome::parse)
            .map(|o| o.message().to_owned());
        // Published, open translations, for hreflang links both ways: a
        // password-protected entry is not advertised.
        let site_lang = state_ref
            .options
            .get("site_language")
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| String::from("en"));
        let mut alternates = Vec::new();
        if let Some(group) = post.translation_group {
            let translations = vyasa_db::repo::PostsRepo::new(state_ref.pool.clone())
                .translations(group)
                .await
                .unwrap_or_default();
            for row in translations {
                if row.id == post.id
                    || row.status != PostStatus::Published
                    || row.password_hash.is_some()
                    || !crate::policy::publicly_openable(
                        &state_ref.plugin_surface,
                        &state_ref.pool,
                        row.post_type,
                    )
                    .await
                {
                    continue;
                }
                alternates.push((
                    if row.lang.is_empty() {
                        site_lang.clone()
                    } else {
                        row.lang.clone()
                    },
                    site.permalinks.path_for(&row),
                ));
            }
        }
        let (newer, older, related) = reading_on(state_ref, &site, &post).await;
        let page_ctx = PageContext {
            title: post.title.clone(),
            post_title: Some(post.title.clone()),
            author: author.clone(),
            date: Some(site.date(published)),
            iso_date: Some(published.to_rfc3339()),
            updated: (post.updated_at.date_naive() != published.date_naive())
                .then(|| site.date(post.updated_at)),
            terms: page_meta::terms_for(state_ref, post.id).await,
            lang: (!post.lang.is_empty()).then(|| post.lang.clone()),
            head: page_meta::Head::entry(&post, &path, author)
                .with_alternates(alternates)
                .with_breadcrumbs(breadcrumbs)
                .with_social_card(card)
                .filtered(state_ref)
                .await
                .render(&site),
            notice,
            regions_extra: vec![
                ("body".to_owned(), content_html.clone()),
                ("content".to_owned(), content_html),
            ],
            // A page that composes itself renders its own tree instead of
            // the theme's `page` body. Anything else leaves this empty and
            // the template lays the entry out exactly as before.
            sections: sections_for_entry(state_ref, &bundle, &post).await,
            // Lets `single-book.html` override `single.html` for a theme
            // that ships one; a theme that does not renders as before.
            post_type_slug: match post.post_type {
                vyasa_db::content_models::PostType::Custom(t) => Some(t.to_owned()),
                _ => None,
            },
            entry: Some(entry_context(state_ref, &post).await),
            entry_slug: Some(post.slug.clone()),
            newer,
            older,
            related,
            // Which page a paginated listing on this entry shows.
            pagination_page: params.page.unwrap_or(1).max(1),
            ..PageContext::default()
        };
        let mut page_ctx = page_ctx;
        page_ctx
            .head
            .push_str(&hreflang_links(state_ref, &site, post.id).await);
        let template = template_for_post_type(post.post_type);
        // The entry's own blocks drive the `toc` block, which resolved to
        // nothing on every public page before they were passed through.
        render_entry(
            state_ref,
            &bundle,
            template,
            &page_ctx,
            post.id,
            &doc.blocks,
            params.reply_to,
            false,
        )
        .await
    };
    if protected {
        respond_private(render).await
    } else {
        // Paginated sub-pages (`?page=N`) are not purged individually at the
        // edge on post events (targeted purges cover the base page path such
        // as `/blog`), so omit `s-maxage` while keeping page-1 edge caching.
        let edge_seconds = params.page.is_some().then_some(0);
        Box::pin(respond_cached_with_edge(
            state_ref,
            &headers,
            key,
            edge_seconds,
            render,
        ))
        .await
    }
}

/// The template slot an entry renders through.
pub(crate) fn template_for_post_type(post_type: PostType) -> TemplateType {
    match post_type {
        PostType::Page => TemplateType::Page,
        _ => TemplateType::Single,
    }
}

/// The entry's own composition, else its type's tree from the theme, else
/// the one its plugin supplies, else empty (meaning `render_page` falls
/// back to the theme's `page` or `single` template tree).
pub(crate) async fn effective_sections_for_entry(
    theme_layout: Option<&vyasa_themes::Layout>,
    plugin_surface: &crate::plugin_surface::PluginSurface,
    post_type: PostType,
    stored_layout: Option<&serde_json::Value>,
) -> Vec<vyasa_themes::Section> {
    let own = vyasa_themes::page_sections(stored_layout);
    if !own.is_empty() {
        return own;
    }
    let PostType::Custom(slug) = post_type else {
        return Vec::new();
    };
    if let Some(tree) = theme_layout.and_then(|l| l.type_sections(slug)) {
        return tree.to_vec();
    }
    plugin_surface.type_layout(slug).await.unwrap_or_default()
}

/// Every section the renderer resolves for an entry: both the active theme's
/// `page`/`single` template tree (always resolved into `regions` by
/// [`vyasa_themes::render_page`]) and the entry's own or type-level body tree
/// ([`effective_sections_for_entry`]).
pub(crate) async fn resolved_sections_for_entry(
    theme_layout: Option<&vyasa_themes::Layout>,
    plugin_surface: &crate::plugin_surface::PluginSurface,
    post_type: PostType,
    stored_layout: Option<&serde_json::Value>,
) -> Vec<vyasa_themes::Section> {
    let entry_sections =
        effective_sections_for_entry(theme_layout, plugin_surface, post_type, stored_layout).await;
    match theme_layout {
        Some(layout) => vyasa_themes::resolved_sections_iter(
            layout,
            template_for_post_type(post_type),
            &entry_sections,
        )
        .cloned()
        .collect(),
        None => entry_sections,
    }
}

/// The entry's own composition, else its type's tree from the theme, else
/// the one its plugin supplies, else none (the theme's `page` / `single`
/// template).
async fn sections_for_entry(
    state: &AppState,
    bundle: &ThemeBundle,
    post: &PostRow,
) -> Vec<vyasa_themes::Section> {
    effective_sections_for_entry(
        Some(&bundle.layout),
        &state.plugin_surface,
        post.post_type,
        post.layout.as_ref(),
    )
    .await
}

/// `hreflang` alternates for an entry that belongs to a translation
/// group with more than one published member. Absolute URLs only (the
/// spec requires them); an entry with no language story emits nothing.
/// `x-default` points at the group's first member, which sorts by
/// language tag — stable, if arbitrary; declaring one explicitly can
/// come later.
async fn hreflang_links(state: &AppState, site: &page_meta::SiteContext, post_id: i64) -> String {
    use std::fmt::Write as _;
    let Ok(all) = state.translations.alternates(post_id).await else {
        return String::new();
    };
    // Only members a visitor may open: a group from before translations
    // had to share a type may hold one of a non-public type.
    let mut alternates = Vec::with_capacity(all.len());
    for alt in all {
        let Ok(t) = PostType::parse(&alt.post_type) else {
            continue;
        };
        if crate::policy::publicly_openable(&state.plugin_surface, &state.pool, t).await {
            alternates.push(alt);
        }
    }
    if alternates.len() < 2 {
        return String::new();
    }
    let mut out = String::new();
    for alt in &alternates {
        let Ok(t) = PostType::parse(&alt.post_type) else {
            continue;
        };
        let Ok(row) = state.posts.get_by_slug(t, &alt.slug).await else {
            continue;
        };
        if let Some(url) = site.absolute(&site.permalinks.path_for(&row)) {
            let _ = write!(
                out,
                "\n<link rel=\"alternate\" hreflang=\"{}\" href=\"{}\">",
                alt.lang, url
            );
        }
    }
    if let Some(first) = alternates.first() {
        if let Ok(t) = PostType::parse(&first.post_type) {
            if let Ok(row) = state.posts.get_by_slug(t, &first.slug).await {
                if let Some(url) = site.absolute(&site.permalinks.path_for(&row)) {
                    let _ = write!(
                        out,
                        "\n<link rel=\"alternate\" hreflang=\"x-default\" href=\"{url}\">"
                    );
                }
            }
        }
    }
    out
}

/// The entry's published ancestors then the entry, as (title, path), for
/// structured data. Empty for an entry at the top of its tree. An ancestor
/// that is not live (draft, private, password) means no trail, rather than
/// one that leaks its title or skips a level.
pub(crate) async fn breadcrumbs_for(
    state: &AppState,
    site: &page_meta::SiteContext,
    post: &PostRow,
    path: &str,
) -> Vec<(String, String)> {
    let Some(tree_path) = post.path.as_deref().filter(|p| p.contains('/')) else {
        return Vec::new();
    };
    let mut trail = Vec::new();
    let mut prefix = String::new();
    let segments: Vec<&str> = tree_path.split('/').collect();
    for segment in &segments[..segments.len() - 1] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        match state.posts.get_by_path(post.post_type, &prefix).await {
            Ok(row) if crate::seo::is_live(row.status) && row.password_hash.is_none() => {
                trail.push((row.title.clone(), site.permalinks.path_for(&row)));
            }
            _ => return Vec::new(),
        }
    }
    trail.push((post.title.clone(), path.to_owned()));
    trail
}

/// Renders one entry, handing the renderer its structured content and the
/// comment being replied to.
#[allow(clippy::too_many_arguments)]
async fn render_entry(
    state: &AppState,
    bundle: &ThemeBundle,
    template: TemplateType,
    page: &PageContext,
    post_id: i64,
    blocks: &[vyasa_core::block::Block],
    reply_to: Option<i64>,
    editor: bool,
) -> Result<String, R> {
    let site = site_meta(state, bundle).await;
    let owned = filtered_page(state, page).await;
    let page = owned.as_ref().unwrap_or(page);
    let registry = crate::plugin_sections::registry_with_plugins(state).await;
    let html = vyasa_themes::render_page(RenderRequest {
        engine: &bundle.engine,
        layout: &bundle.layout,
        registry: &registry,
        tokens: &bundle.tokens,
        template,
        site: &site,
        page,
        post_id: Some(post_id),
        queries: state.content_queries.as_ref(),
        content_blocks: Some(blocks),
        reply_to,
        editor,
    })
    .await
    .map_err(internal)?;
    Ok(finish_page(state, html).await)
}

/// The markdown mirror of a published entry, when `slug` asks for one
/// with a `.md` suffix.
///
/// AI answer engines cite what they can read cleanly; this is the same
/// block document as the HTML page, serialized as markdown at a sibling
/// URL. Anything a visitor could not read stays unreadable here too:
/// unpublished and password-protected entries 404 rather than leak
/// through the mirror.
pub(super) async fn markdown_mirror(
    state: &AppState,
    t: PostType,
    slug: &str,
    headers: &HeaderMap,
) -> R {
    let Ok(post) = state.posts.get_by_slug(t, slug).await else {
        return missing(state).await;
    };
    markdown_of(state, post, headers).await
}

/// [`markdown_mirror`] for an entry of a hierarchical type, by path.
async fn markdown_mirror_path(state: &AppState, t: PostType, path: &str, headers: &HeaderMap) -> R {
    let Ok(post) = state.posts.get_by_path(t, path).await else {
        return missing(state).await;
    };
    markdown_of(state, post, headers).await
}

/// The body of an entry as Markdown, then its non-empty text fields, labelled.
pub(crate) async fn entry_markdown(state: &AppState, post: &PostRow) -> String {
    use std::fmt::Write as _;
    let doc: vyasa_core::BlockDocument = serde_json::from_value(post.content.clone())
        .unwrap_or_else(|_| vyasa_core::BlockDocument::new(Vec::new()));
    let mut md = vyasa_themes::blocks_to_markdown(&doc.blocks);
    let mut defs = crate::entry_fields::Definitions::default();
    let facts =
        crate::entry_fields::text_values(defs.of(&state.pool, post.post_type).await, &post.meta);
    if !facts.is_empty() {
        md.push_str("\n\n---\n\n");
        for (label, value) in facts {
            let _ = writeln!(md, "**{label}:** {value}\n");
        }
    }
    md
}

async fn markdown_of(state: &AppState, post: PostRow, headers: &HeaderMap) -> R {
    use std::fmt::Write as _;
    if !matches!(post.status, PostStatus::Published) || post.password_hash.is_some() {
        return missing(state).await;
    }
    // Read before the text is made, so a block that opens meanwhile shortens the lifetime.
    let boundary = serde_json::from_value::<vyasa_core::BlockDocument>(post.content.clone())
        .ok()
        .and_then(|d| vyasa_themes::next_timed_boundary(&d.blocks));
    let body = entry_markdown(state, &post).await;
    let origin = crate::feeds::origin_from_headers(headers);
    let site = page_meta::SiteContext::load(state, &origin).await;
    let path = crate::permalinks::path(state, &post).await;
    let canonical = site
        .absolute(&path)
        .unwrap_or_else(|| format!("{origin}{path}"));
    let published = post.published_at.unwrap_or(post.created_at);
    let mut md = format!("# {}\n\n", post.title);
    let excerpt = post.excerpt.as_deref().unwrap_or("").trim();
    if !excerpt.is_empty() {
        let _ = writeln!(md, "> {excerpt}\n");
    }
    let _ = writeln!(
        md,
        "Published {} · Canonical: {canonical}\n\n---\n",
        published.format("%Y-%m-%d")
    );
    md.push_str(&body);
    crate::public::cacheable::cacheable(
        headers,
        "text/markdown; charset=utf-8",
        crate::public::cacheable::max_age_until(crate::public::cacheable::FEED_MAX_AGE, boundary),
        md,
    )
}

/// `GET /post/{slug}`.
pub async fn single_post(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(params): Query<EntryParams>,
    headers: HeaderMap,
) -> R {
    if let Some(bare) = slug.strip_suffix(".md") {
        return markdown_mirror(&state, PostType::Post, bare, &headers).await;
    }
    single_impl(state, PostType::Post, slug, headers, params).await
}

/// `GET /{slug}` — pages claim the root namespace.
pub async fn single_page(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(params): Query<EntryParams>,
    headers: HeaderMap,
) -> R {
    // `/{slug}` is the page namespace, but it is also where a registered
    // post type's archive lives. A page wins: pages predate any plugin,
    // and a plugin must not be able to hide one by picking its slug.
    //
    // The in-memory registry is consulted first on purpose. Asking the
    // database whether a page exists before consulting it put an extra
    // query on every single `/{slug}` request on every site, including the
    // overwhelming majority with no custom post types at all.
    if let Some(bare) = slug.strip_suffix(".md") {
        return markdown_mirror(&state, PostType::Page, bare, &headers).await;
    }
    if let Some(decl) =
        crate::entry_fields::served_type_by_base(&state.plugin_surface, &state.pool, &slug).await
    {
        if decl.public
            && decl.has_archive
            && state
                .posts
                .get_by_slug(PostType::Page, &slug)
                .await
                .is_err()
        {
            // A documentation-style type has no listing: its address is
            // the first page in reading order.
            if decl.hierarchical {
                if let Ok(post_type) = PostType::parse(&decl.slug) {
                    return match PostsRepo::new(state.pool.clone())
                        .first_root(post_type)
                        .await
                    {
                        Ok(Some(first)) => {
                            let to = crate::permalinks::path(&state, &first).await;
                            found(&to)
                        }
                        _ => missing(&state).await,
                    };
                }
            }
            return custom_archive(&state, &decl, params.page.unwrap_or(1), &headers).await;
        }
    }
    single_impl(state, PostType::Page, slug, headers, params).await
}

/// `GET /{type}/{*rest}` — one entry of a registered post type (a
/// plugin's or an administrator's): `/{base}/{slug}` for a flat type,
/// `/{base}/{path…}` for a hierarchical one.
pub async fn custom_entry(
    State(state): State<AppState>,
    Path((first, rest)): Path<(String, String)>,
    Query(params): Query<EntryParams>,
    headers: HeaderMap,
) -> R {
    // `/{first}/…` is claimed by two kinds of registration. Post
    // types win, and `collect_taxonomies` refuses a slug a post type
    // already holds, so the two can never both match.
    if let Some(decl) =
        crate::entry_fields::served_type_by_base(&state.plugin_surface, &state.pool, &first).await
    {
        let Ok(post_type) = PostType::parse(&decl.slug) else {
            return missing(&state).await;
        };
        if !decl.public {
            return missing(&state).await;
        }
        if decl.hierarchical {
            if let Some(bare) = rest.strip_suffix(".md") {
                return markdown_mirror_path(&state, post_type, bare, &headers).await;
            }
            // `/{base}/search` is a sub-route of the type, not an entry:
            // it hands over to the site search scoped to the type.
            if rest == "search" {
                return found(&search_address(&decl.slug, &params));
            }
            // One canonical address: no trailing slash.
            if let Some(to) = canonical_entry_path(&first, &rest) {
                if to != format!("/{first}/{rest}") {
                    return moved(&to);
                }
            }
            let Ok(post) = state.posts.get_by_path(post_type, &rest).await else {
                // A dot in a path segment (a version, `engine/0.2`) is a
                // hyphen in the stored slug; send the dotted address there.
                if let Some(to) = canonical_entry_path(&first, &rest) {
                    let to_rest = to
                        .trim_start_matches('/')
                        .trim_start_matches(first.as_str());
                    let to_rest = to_rest.trim_start_matches('/');
                    if to_rest != rest && state.posts.get_by_path(post_type, to_rest).await.is_ok()
                    {
                        return moved(&to);
                    }
                }
                return missing(&state).await;
            };
            return Box::pin(render_single(state, post, headers, params)).await;
        }
        if rest.contains('/') {
            return missing(&state).await;
        }
        if let Some(bare) = rest.strip_suffix(".md") {
            return markdown_mirror(&state, post_type, bare, &headers).await;
        }
        return single_impl(state, post_type, rest, headers, params).await;
    }
    // A type that moved to another base keeps answering at its slug.
    if let Some(decl) =
        crate::entry_fields::served_type(&state.plugin_surface, &state.pool, &first).await
    {
        if decl.public && decl.base != first {
            return moved(&format!("/{}/{rest}", decl.base));
        }
        return missing(&state).await;
    }
    if rest.contains('/') {
        return missing(&state).await;
    }
    if let Some(decl) = state.plugin_surface.taxonomy(&first).await {
        if !decl.public {
            return missing(&state).await;
        }
        // The interned name, not the request's copy: `archive_impl` takes
        // a `&'static str` because it keys the cache with it.
        let Ok(tax) = vyasa_db::content_models::Taxonomy::parse(&first) else {
            return missing(&state).await;
        };
        return Box::pin(archive_impl(
            state,
            tax.as_str(),
            rest,
            params.page.unwrap_or(1),
            headers,
        ))
        .await;
    }
    missing(&state).await
}

/// The canonical address of `/{base}/{rest}` for a hierarchical type: no
/// trailing slash, and each path segment as stored (a dot, as in a version
/// `0.2`, is a hyphen in a slug). `None` when `rest` is empty.
fn canonical_entry_path(base: &str, rest: &str) -> Option<String> {
    let segs: Vec<String> = rest
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.contains('.') && s.strip_suffix(".md").is_none() {
                vyasa_common::slugify(s)
            } else {
                s.to_owned()
            }
        })
        .collect();
    (!segs.is_empty()).then(|| format!("/{base}/{}", segs.join("/")))
}

/// A `302` to `to`.
fn found(to: &str) -> R {
    match axum::http::HeaderValue::from_str(to) {
        Ok(value) => (StatusCode::FOUND, [(header::LOCATION, value)]).into_response(),
        Err(_) => crate::public::errors::internal_error(),
    }
}

/// A `301` to `to`.
fn moved(to: &str) -> R {
    match axum::http::HeaderValue::from_str(to) {
        Ok(value) => (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, value)]).into_response(),
        Err(_) => crate::public::errors::internal_error(),
    }
}

/// Percent-encodes a query value (spaces as `%20`).
fn percent_encode(raw: &str) -> String {
    raw.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The site search address for `/{base}/search?q=…&term=…`.
fn search_address(type_slug: &str, params: &EntryParams) -> String {
    let mut to = format!(
        "/search?s={}&type={}",
        percent_encode(params.q.as_deref().unwrap_or("")),
        percent_encode(type_slug)
    );
    if let Some(term) = params.term.as_deref().filter(|t| !t.is_empty()) {
        to.push_str("&term=");
        to.push_str(&percent_encode(term));
    }
    to
}

/// At most this many pinned entries in a type archive's `featured` list.
const FEATURED_MAX: u32 = 6;

/// The listing for one registered post type.
async fn custom_archive(
    state: &AppState,
    decl: &crate::entry_fields::TypeDecl,
    page_no: u32,
    headers: &HeaderMap,
) -> R {
    let Ok(post_type) = PostType::parse(&decl.slug) else {
        return missing(state).await;
    };
    let Ok(bundle) = load_bundle(state).await else {
        return crate::public::errors::internal_error();
    };
    let page_no = page_no.max(1);
    // Through the keys module: written by hand this key lacked the "t"
    // namespace prefix the invalidator sweeps, so no content event ever
    // purged a custom-type archive.
    let key = keys::archive(&bundle.version, "type", &decl.slug, page_no);
    let plural = decl.plural.clone();
    let base = decl.archive_path();
    let origin = crate::feeds::origin_from_headers(headers);
    respond_cached(state, headers, Some(key), async move {
        let site = page_meta::SiteContext::load(state, &origin).await;
        let per_page = u32::try_from(site.per_page).unwrap_or(10);
        let filter = PostFilter {
            status: Some(PostStatus::Published),
            post_type: Some(post_type),
            limit: per_page + 1,
            offset: (page_no - 1).saturating_mul(per_page),
            ..PostFilter::default()
        };
        let mut rows = state.posts.list(&filter).await.map_err(internal)?;
        let has_more = rows.len() > per_page as usize;
        rows.truncate(per_page as usize);
        // The type's pinned entries, newest first, for a "Featured" block
        // on the first page; the listing itself keeps its plain order.
        let featured_rows = if page_no == 1 {
            state
                .posts
                .list(&PostFilter {
                    status: Some(PostStatus::Published),
                    post_type: Some(post_type),
                    sticky: Some(true),
                    limit: FEATURED_MAX,
                    ..PostFilter::default()
                })
                .await
                .map_err(internal)?
        } else {
            Vec::new()
        };
        let page_ctx = PageContext {
            title: plural.clone(),
            archive_title: Some(plural.clone()),
            posts: cards(state, &site, &rows).await,
            featured: cards(state, &site, &featured_rows).await,
            categories: category_counts(state, post_type.as_str()).await,
            pagination_page: page_no,
            pagination_next: has_more.then(|| format!("{base}?page={}", page_no + 1)),
            pagination_prev: (page_no > 1).then(|| format!("{base}?page={}", page_no - 1)),
            head: page_meta::Head::page(&base, &plural, &format!("All {plural}."))
                .filtered(state)
                .await
                .render(&site),
            post_type_slug: Some(decl.slug.clone()),
            ..PageContext::default()
        };
        do_render(state, &bundle, TemplateType::Archive, &page_ctx, None).await
    })
    .await
}

fn password_form(post_id: i64) -> R {
    // The form used to post to "{permalink}/password", and only the post
    // permalink had such a route: a protected page posted to
    // /{slug}/password, which is the GET-only entry route (405), and a
    // custom-type entry to /{type}/{slug}/password, which is nothing (404).
    // Even the handler assumed PostType::Post. So a protected page or
    // custom entry could never be unlocked by anyone, and the Unlock
    // button just failed. One endpoint, the id in the form, no guessing.
    //
    // No Cache-Control at all let a browser keep the gate heuristically,
    // so a visitor who had just unlocked the post could be shown the form
    // again from their own cache.
    (
        [(header::CACHE_CONTROL, PRIVATE_CACHE_CONTROL)],
        Html(format!(
            "<!doctype html><html><head><title>Protected</title></head><body>\
         <form method=\"post\" action=\"/unlock\" class=\"vy-password\">\
         <input type=\"hidden\" name=\"post_id\" value=\"{post_id}\">\
         <p>This content is password protected.</p>\
         <input type=\"password\" name=\"password\" aria-label=\"Password\">\
         <button type=\"submit\">Unlock</button></form></body></html>"
        )),
    )
        .into_response()
}

/// The unlock token the request's cookie carries for this entry, if any
/// (not yet verified).
pub(crate) fn unlock_cookie(headers: &HeaderMap, post_id: i64) -> Option<&str> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| find_cookie(c, &format!("vy_post_{post_id}")))
}

/// Whether the request carries a valid unlock cookie for this post.
fn unlocked_by_cookie(state: &AppState, headers: &HeaderMap, post_id: i64) -> bool {
    unlock_cookie(headers, post_id).is_some_and(|token| {
        state
            .posts
            .verify_token(post_id, token, &state.private_token_secret)
            .is_ok()
    })
}

fn find_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    cookie_header.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == name).then_some(v)
    })
}

/// `POST /post/{slug}/password` — verify and set short-lived unlock cookie.
pub async fn unlock_post(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    body: String,
) -> R {
    // Kept for links and forms that predate /unlock; posts only, as before.
    let Ok(post) = state.posts.get_by_slug(PostType::Post, &slug).await else {
        return missing(&state).await;
    };
    unlock_by_id(&state, post.id, &body).await
}

/// `POST /unlock` — the gate for every kind of entry, addressed by id.
pub async fn unlock(State(state): State<AppState>, body: String) -> R {
    let Some(post_id) = form_field(&body, "post_id").and_then(|v| v.parse::<i64>().ok()) else {
        return (StatusCode::BAD_REQUEST, "missing post_id field").into_response();
    };
    unlock_by_id(&state, post_id, &body).await
}

async fn unlock_by_id(state: &AppState, post_id: i64, body: &str) -> R {
    let Some(password) = form_field(body, "password") else {
        return (StatusCode::BAD_REQUEST, "missing password field").into_response();
    };
    let Ok(post) = state.posts.get(post_id).await else {
        return missing(state).await;
    };
    if post.password_hash.is_none() {
        return (StatusCode::BAD_REQUEST, "post is not protected").into_response();
    }
    match state
        .posts
        .verify_and_generate_token(post.id, &password, &state.private_token_secret)
        .await
    {
        Ok(token) => {
            let mut resp =
                Redirect::to(&crate::permalinks::path(state, &post).await).into_response();
            let cookie = format!(
                "vy_post_{}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=900",
                post.id
            );
            if let Ok(v) = header::HeaderValue::from_str(&cookie) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
            resp
        }
        Err(_) => password_form(post.id),
    }
}

fn form_field(body: &str, name: &str) -> Option<String> {
    body.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| urldecode(v))
    })
}

fn urldecode(v: &str) -> String {
    let bytes = v.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'%'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Deserialize, Default)]
pub struct ArchiveParams {
    #[serde(default)]
    pub page: Option<u32>,
}

/// `GET /archive/{year}/{month}` — entries published in one month.
///
/// The `archives` block has always produced links like this; until now
/// there was no route behind them, so every month in a site's archive
/// list led to the 404 page.
pub async fn date_archive(
    State(state): State<AppState>,
    Path((year, month)): Path<(i32, u32)>,
    Query(q): Query<ArchiveParams>,
    headers: HeaderMap,
) -> R {
    if !(1..=12).contains(&month) || !(1970..=3000).contains(&year) {
        return missing(&state).await;
    }
    let state_ref = &state;
    let Ok(bundle) = load_bundle(state_ref).await else {
        return crate::public::errors::internal_error();
    };
    let page_no = q.page.unwrap_or(1).max(1);
    let key = keys::archive(
        &bundle.version,
        "date",
        &format!("{year}-{month:02}"),
        page_no,
    );
    let origin = crate::feeds::origin_from_headers(&headers);
    respond_cached(state_ref, &headers, Some(key), async move {
        let site = page_meta::SiteContext::load(state_ref, &origin).await;
        let per_page = u32::try_from(site.per_page).unwrap_or(10);
        let filter = PostFilter {
            status: Some(PostStatus::Published),
            post_type: Some(PostType::Post),
            published_month: Some((year, month)),
            limit: per_page + 1,
            offset: (page_no - 1).saturating_mul(per_page),
            ..PostFilter::default()
        };
        let mut rows = state_ref.posts.list(&filter).await.map_err(internal)?;
        let has_more = rows.len() > per_page as usize;
        rows.truncate(per_page as usize);
        let label = format!("{} {year}", MONTH_NAMES[(month as usize - 1).min(11)]);
        let base = format!("/archive/{year}/{month:02}");
        let page_ctx = PageContext {
            title: label.clone(),
            archive_title: Some(label.clone()),
            posts: cards(state_ref, &site, &rows).await,
            pagination_page: page_no,
            pagination_next: has_more.then(|| format!("{base}?page={}", page_no + 1)),
            pagination_prev: (page_no > 1).then(|| format!("{base}?page={}", page_no - 1)),
            head: page_meta::Head::page(&base, &label, &format!("Entries from {label}."))
                .filtered(state_ref)
                .await
                .render(&site),
            ..PageContext::default()
        };
        do_render(state_ref, &bundle, TemplateType::Archive, &page_ctx, None).await
    })
    .await
}

/// Month names for date-archive titles.
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `GET /category/{slug}` / `GET /tag/{slug}` share archive rendering.
macro_rules! archive_handler {
    ($name:ident, $tax:expr) => {
        pub async fn $name(
            State(state): State<AppState>,
            Path(slug): Path<String>,
            Query(q): Query<ArchiveParams>,
            headers: HeaderMap,
        ) -> R {
            archive_impl(state, $tax, slug, q.page.unwrap_or(1), headers).await
        }
    };
}

archive_handler!(category_archive, "category");
archive_handler!(tag_archive, "tag");

async fn archive_impl(
    state: AppState,
    taxonomy: &'static str,
    slug: String,
    page_no: u32,
    headers: HeaderMap,
) -> R {
    // Every other paginated handler clamps first; this one subtracted on
    // the raw value, so `?page=0` underflowed -- a panic and a dropped
    // connection in debug builds, OFFSET 4294967295 in release.
    let page_no = page_no.max(1);
    let state_ref = &state;
    let Ok(bundle) = load_bundle(state_ref).await else {
        return crate::public::errors::internal_error();
    };
    // A registered taxonomy's name is interned, so `parse` hands back a
    // `Taxonomy` that carries the same `&'static str` this function was
    // called with.
    let Ok(tax) = vyasa_db::content_models::Taxonomy::parse(taxonomy) else {
        return missing(&state).await;
    };
    let terms_repo = vyasa_db::repo::TermsRepo::new(state.pool.clone());
    let Ok(term) = terms_repo.get_by_slug(tax, &slug).await else {
        return missing(&state).await;
    };
    let key = keys::archive(&bundle.version, taxonomy, &slug, page_no.max(1));
    let origin = crate::feeds::origin_from_headers(&headers);
    respond_cached(state_ref, &headers, Some(key), async move {
        let site = page_meta::SiteContext::load(state_ref, &origin).await;
        let per_page = u32::try_from(site.per_page).unwrap_or(10);
        let filter = PostFilter {
            status: Some(PostStatus::Published),
            term_id: Some(term.id),
            limit: per_page + 1,
            offset: (page_no - 1).saturating_mul(per_page),
            readable_types: crate::policy::readable_custom_types(state_ref, None).await,
            ..PostFilter::default()
        };
        let mut rows = state_ref.posts.list(&filter).await.map_err(internal)?;
        let has_more = rows.len() > per_page as usize;
        rows.truncate(per_page as usize);
        let base = format!("/{taxonomy}/{slug}");
        let page_ctx = PageContext {
            title: format!("{} — {taxonomy}", term.name),
            archive_title: Some(term.name.clone()),
            archive_feed_url: Some(format!("{base}/feed.xml")),
            posts: cards(state_ref, &site, &rows).await,
            // A category archive offers the other categories, as /blog does.
            categories: if taxonomy == "category" {
                category_counts(state_ref, PostType::Post.as_str()).await
            } else {
                Vec::new()
            },
            pagination_page: page_no,
            pagination_next: has_more.then(|| format!("{base}?page={}", page_no + 1)),
            pagination_prev: (page_no > 1).then(|| format!("{base}?page={}", page_no - 1)),
            head: page_meta::Head::page(
                &base,
                &term.name,
                &format!("Posts filed under {}.", term.name),
            )
            .filtered(state_ref)
            .await
            .render(&site),
            ..PageContext::default()
        };
        do_render(state_ref, &bundle, TemplateType::Archive, &page_ctx, None).await
    })
    .await
}

/// `GET /author/{username}` — one person's published posts, with their
/// avatar and bio in the archive header.
pub async fn author_archive(
    State(state): State<AppState>,
    Path(username): Path<String>,
    Query(q): Query<ArchiveParams>,
    headers: HeaderMap,
) -> R {
    let page_no = q.page.unwrap_or(1).max(1);
    let state_ref = &state;
    let Ok(bundle) = load_bundle(state_ref).await else {
        return crate::public::errors::internal_error();
    };
    // One indexed lookup, not a scan of the first ten thousand accounts; and
    // an account that has not confirmed its address has no public page.
    let users = vyasa_db::repo::UsersRepo::new(state.pool.clone());
    let Ok(Some(author)) = users.public_author_by_username(&username).await else {
        return missing(&state).await;
    };
    let key = keys::archive(&bundle.version, "author", &author.username, page_no);
    let origin = crate::feeds::origin_from_headers(&headers);
    respond_cached(state_ref, &headers, Some(key), async move {
        let site = page_meta::SiteContext::load(state_ref, &origin).await;
        let per_page = u32::try_from(site.per_page).unwrap_or(10);
        let filter = PostFilter {
            status: Some(PostStatus::Published),
            post_type: Some(PostType::Post),
            author_id: Some(author.id),
            limit: per_page + 1,
            offset: (page_no - 1).saturating_mul(per_page),
            ..PostFilter::default()
        };
        let mut rows = state_ref.posts.list(&filter).await.map_err(internal)?;
        let has_more = rows.len() > per_page as usize;
        rows.truncate(per_page as usize);
        let base = format!("/author/{}", author.username);
        let description = if author.bio.trim().is_empty() {
            format!("Posts by {}.", author.display_name)
        } else {
            author.bio.clone()
        };
        let page_ctx = PageContext {
            title: format!("{} — author", author.display_name),
            archive_title: Some(author.display_name.clone()),
            archive_description: Some(description.clone()),
            archive_image: author
                .avatar_media_id
                .map(|id| format!("/api/v1/media/{id}/raw")),
            posts: cards(state_ref, &site, &rows).await,
            pagination_page: page_no,
            pagination_next: has_more.then(|| format!("{base}?page={}", page_no + 1)),
            pagination_prev: (page_no > 1).then(|| format!("{base}?page={}", page_no - 1)),
            head: page_meta::Head::page(&base, &author.display_name, &description)
                .filtered(state_ref)
                .await
                .render(&site),
            ..PageContext::default()
        };
        do_render(state_ref, &bundle, TemplateType::Archive, &page_ctx, None).await
    })
    .await
}

/// Re-reads search hits through the repository, so status and visibility
/// rules are applied by the same code path as everywhere else.
async fn published_by_id(state: &AppState, ids: &[i64]) -> Vec<PostRow> {
    let public_custom = crate::policy::PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let mut found = Vec::with_capacity(ids.len());
    for id in ids {
        if let Ok(row) = state.posts.get(*id).await {
            if row.status == PostStatus::Published
                && row.password_hash.is_none()
                && public_custom.opens(row.post_type)
            {
                found.push(row);
            }
        }
    }
    found
}

/// The ranked hits for a search term, with their snippets.
///
/// Prefers the full-text index and falls back to `None` (which the caller
/// turns into a SQL substring match) when the index is unavailable or has
/// nothing, so search still works on a deployment that has not been
/// reindexed. Snippets travel with the hits: they say *why* a post
/// matched, and were once computed and discarded.
async fn search_hits(
    state: &AppState,
    term: &str,
    scope: &vyasa_search::Scope,
) -> Option<Vec<(i64, String)>> {
    let hits: Option<Vec<(i64, String)>> = match (&state.search_index, term.is_empty()) {
        (Some(index), false) => index
            .search_scoped(term, scope, usize::try_from(PAGE_SIZE).unwrap_or(10), 0)
            .ok()
            .filter(|hits| !hits.is_empty())
            .map(|hits| {
                hits.into_iter()
                    .map(|h| (i64::try_from(h.id).unwrap_or_default(), h.snippet))
                    .collect()
            }),
        _ => None,
    };
    // Semantic search re-orders the full-text candidates by meaning when
    // the site has an embedding model and the switch on.
    let list = hits?;
    if !crate::ai_features::AiSettings::load(state)
        .await
        .semantic_search
    {
        return Some(list);
    }
    let order = crate::ai_features::semantic_rerank(
        state,
        None,
        term,
        list.iter().map(|(id, _)| *id).collect(),
    )
    .await;
    let mut list = list;
    list.sort_by_key(|(id, _)| order.iter().position(|o| o == id).unwrap_or(usize::MAX));
    Some(list)
}

/// `GET /search?s=…` — full-text via Tantivy with DB fallback.
#[allow(clippy::too_many_lines)]
pub async fn search(
    State(state): State<AppState>,
    Query(q): Query<ListParams>,
    headers: HeaderMap,
) -> R {
    let state_ref = &state;
    let Ok(bundle) = load_bundle(state_ref).await else {
        return crate::public::errors::internal_error();
    };
    // Plugins get the terms before the index does, so a synonym expander
    // or a spelling corrector changes what is searched rather than only
    // how the results are displayed. The rewritten term is what the cache
    // key uses, so two spellings that resolve to the same query share a
    // cached page.
    let term = crate::plugin_hooks::filter(
        state_ref,
        crate::plugin_hooks::filters::SEARCH_QUERY,
        q.search.clone().unwrap_or_default(),
    )
    .await;
    // The page number belongs in the key: without it every page of a
    // search answered — and cached — as page one.
    let page_no = q.page.unwrap_or(1).max(1);
    // The scope is part of what was asked, so it is part of the key.
    let scope = vyasa_search::Scope {
        post_type: q.post_type.clone().filter(|t| !t.is_empty()),
        term: q.term.clone().filter(|t| t.contains(':')),
    };
    let key = keys::search(
        &bundle.version,
        &format!(
            "{term}\u{1f}{}\u{1f}{}",
            scope.post_type.as_deref().unwrap_or(""),
            scope.term.as_deref().unwrap_or("")
        ),
        page_no,
    );
    let origin = crate::feeds::origin_from_headers(&headers);
    respond_cached(state_ref, &headers, Some(key), async move {
        let site = page_meta::SiteContext::load(state_ref, &origin).await;
        let per_page = u32::try_from(site.per_page).unwrap_or(10);
        let hits = search_hits(state_ref, &term, &scope).await;
        let indexed_ids: Option<Vec<i64>> =
            hits.as_ref().map(|h| h.iter().map(|(id, _)| *id).collect());

        let rows = if let Some(ids) = indexed_ids {
            published_by_id(state_ref, &ids).await
        } else if scope.term.is_some() {
            // The SQL fallback cannot honour a term, and showing results
            // from outside the scope would be wrong: no match is no match.
            Vec::new()
        } else {
            // Only types the public may see: no patterns, no custom type
            // that is not served publicly.
            let filter = PostFilter {
                status: Some(PostStatus::Published),
                search: Some(term.clone()).filter(|t| !t.is_empty()),
                post_type: scope
                    .post_type
                    .as_deref()
                    .and_then(|t| PostType::parse(t).ok()),
                limit: per_page + 1,
                offset: (page_no - 1).saturating_mul(per_page),
                readable_types: crate::policy::readable_custom_types(state_ref, None).await,
                ..PostFilter::default()
            };
            vyasa_db::repo::PostsRepo::new(state_ref.pool.clone())
                .list_visible(&filter, false, None)
                .await
                .map_err(internal)?
        };
        let has_more = rows.len() > per_page as usize;
        let rows: Vec<_> = rows.into_iter().take(per_page as usize).collect();
        let mut posts = cards(state_ref, &site, &rows).await;
        if let Some(hits) = &hits {
            for card in &mut posts {
                // Match by URL rather than index position: the repository
                // read drops anything no longer published, so the two lists
                // can differ in length.
                if let Some((_, snippet)) = rows
                    .iter()
                    .find(|row| site.permalinks.path_for(row) == card.url)
                    .and_then(|row| hits.iter().find(|(id, _)| *id == row.id))
                {
                    card.snippet.clone_from(snippet);
                }
            }
        }
        let mut query = urlencode(&term);
        if let Some(t) = &scope.post_type {
            query.push_str("&type=");
            query.push_str(&urlencode(t));
        }
        if let Some(t) = &scope.term {
            query.push_str("&term=");
            query.push_str(&urlencode(t));
        }
        let heading = match scope.post_type.as_deref() {
            Some(t) => {
                let plural =
                    crate::entry_fields::served_type(&state_ref.plugin_surface, &state_ref.pool, t)
                        .await
                        .map_or_else(|| t.to_owned(), |d| d.plural);
                format!("Search: {term} in {plural}")
            }
            None => format!("Search: {term}"),
        };
        let page_ctx = PageContext {
            title: heading.clone(),
            archive_title: Some(term.clone()),
            posts,
            pagination_page: page_no,
            pagination_next: has_more.then(|| format!("/search?s={query}&page={}", page_no + 1)),
            pagination_prev: (page_no > 1)
                .then(|| format!("/search?s={query}&page={}", page_no - 1)),
            // A search result page is thin content; keep it out of the index.
            head: {
                let mut head = page_meta::Head::page("/search", &heading, "");
                head.indexable = false;
                head.filtered(state_ref).await.render(&site)
            },
            ..PageContext::default()
        };
        do_render(state_ref, &bundle, TemplateType::Search, &page_ctx, None).await
    })
    .await
}

/// `GET /preview/{post_id}?token=…` — signed draft preview.
pub async fn preview(
    State(state): State<AppState>,
    Path(post_id): Path<i64>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> R {
    let Some(token) = params.get("token") else {
        return missing(&state).await;
    };
    if state
        .revisions
        .verify_preview_token(post_id, token, &state.private_token_secret)
        .is_err()
    {
        return (StatusCode::FORBIDDEN, "invalid or expired preview token").into_response();
    }
    let Ok(bundle) = load_bundle(&state).await else {
        return crate::public::errors::internal_error();
    };
    let Ok(post) = state.posts.get(post_id).await else {
        return missing(&state).await;
    };
    let mut doc: vyasa_core::BlockDocument = serde_json::from_value(post.content.clone())
        .unwrap_or_else(|_| vyasa_core::BlockDocument::new(Vec::new()));
    crate::plugin_blocks::resolve(&state, &mut doc.blocks).await;
    crate::patterns::resolve(&state, &mut doc.blocks).await;
    crate::forms::resolve(&state, &mut doc.blocks).await;
    let content_html = match render_post_blocks(&state, post.post_type, &doc.blocks).await {
        Ok(h) => h,
        Err(e) => return internal(e),
    };
    let page_ctx = PageContext {
        title: format!("Preview: {}", post.title),
        post_title: Some(post.title.clone()),
        regions_extra: vec![
            ("body".to_owned(), content_html.clone()),
            ("content".to_owned(), content_html),
        ],
        // A composed page previewed without its own sections showed the
        // theme's default entry layout -- the one thing the author was
        // trying to look at was the thing left out.
        sections: sections_for_entry(&state, &bundle, &post).await,
        post_type_slug: match post.post_type {
            PostType::Custom(t) => Some(t.to_owned()),
            _ => None,
        },
        entry: Some(entry_context(&state, &post).await),
        entry_slug: Some(post.slug.clone()),
        ..PageContext::default()
    };
    // The template the entry will actually publish through, not always
    // `single`: a page previewed as a post got a byline and a date.
    let template = template_for_post_type(post.post_type);
    match do_render(&state, &bundle, template, &page_ctx, Some(post.id)).await {
        // Token-gated and unpublished: nothing between here and the
        // author may keep a copy.
        Ok(html) => (
            [
                (header::CACHE_CONTROL, PRIVATE_CACHE_CONTROL),
                (header::VARY, "Cookie"),
            ],
            Html(html),
        )
            .into_response(),
        Err(resp) => resp,
    }
}

/// The themed 404: the active theme's tokens, templates and chrome.
///
/// `render_standalone` builds a fresh built-in engine with no tokens, so
/// the "themed" 404 shared nothing with the site around it — no palette,
/// no header, no theme override.
pub async fn themed_not_found(state: &AppState) -> Option<String> {
    let bundle = load_bundle(state).await.ok()?;
    // Marked noindex below, so it needs no canonical and no origin.
    let site = page_meta::SiteContext::load(state, "").await;
    let page = PageContext {
        title: "Page not found".into(),
        head: {
            let mut head = page_meta::Head::page("/", "Page not found", "");
            head.indexable = false;
            head.filtered(state).await.render(&site)
        },
        ..PageContext::default()
    };
    render_raw(
        state,
        &bundle,
        TemplateType::NotFound,
        &page,
        None,
        false,
        None,
    )
    .await
    .ok()
}

/// Renders a standalone template (used as a last resort by the 404).
pub fn render_standalone(name: &str, title: &str) -> Result<String, String> {
    let engine = Engine::builtin().map_err(|e| e.to_string())?;
    let ctx = serde_json::json!({
        "site": {"name": "Vyasa", "tagline": "", "lang": "en"},
        "page": {"title": title, "direction": "ltr", "template": name, "tokens_css": "",
                 // No theme is loaded on this path — it is the last-resort
                 // 404 — so the default breakpoints are the right ones.
                 "base_css": vyasa_themes::base_css(&vyasa_themes::TokenSet::default())},
        "posts": [],
        "pagination": {},
        "regions": {"header": "", "nav": "", "sidebar_left": "", "sidebar_right": "", "footer": ""}
    });
    engine.render_json(name, &ctx).map_err(|e| e.to_string())
}

/// The Vyasa mark in brand red, the default identity of a site that has
/// not chosen its own logo or favicon yet.
pub const BRAND_MARK_SVG: &str = include_str!("../../../../assets/mark-light.svg");

/// `GET /brand/mark.svg` — the default mark.
pub async fn brand_mark() -> R {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        BRAND_MARK_SVG,
    )
        .into_response()
}

/// `GET /favicon.ico` — serves the media referenced by
/// `site_favicon_media_id`, with immutable-style cache headers; the
/// brand mark when none is set, so a tab is never blank.
pub async fn favicon(State(state): State<AppState>) -> R {
    let configured = state
        .options
        .get("site_favicon_media_id")
        .await
        .is_ok_and(|v| v.as_i64().is_some());
    if !configured {
        return brand_mark().await;
    }
    serve_media_option(&state, "site_favicon_media_id").await
}

/// `GET /logo` — serves `site_logo_media_id`.
pub async fn logo(State(state): State<AppState>) -> R {
    serve_media_option(&state, "site_logo_media_id").await
}

async fn serve_media_option(state: &AppState, key: &str) -> R {
    let Ok(Some(id)) = state.options.get(key).await.map(|v| v.as_i64()) else {
        return (StatusCode::NOT_FOUND, "not configured").into_response();
    };
    match state.media.get(id).await {
        Ok(row) => match state.media.get_bytes(&row).await {
            Ok(bytes) => {
                // An SVG logo is served sandboxed, as on the media route.
                let extra = crate::rest::media::svg_headers(&row.mime);
                let mut response = (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, row.mime),
                        (header::CACHE_CONTROL, "public, max-age=3600".to_owned()),
                    ],
                    axum::body::Body::from(bytes),
                )
                    .into_response();
                for (name, value) in extra {
                    response.headers_mut().insert(name, value);
                }
                response
            }
            Err(_) => not_found(),
        },
        Err(_) => not_found(),
    }
}

/// `GET /theme-assets/shared.css` — the rules every page of the active theme shares.
///
/// Pages link it as `/theme-assets/shared.css?v=<content hash>`, so a response for the
/// current hash can be cached for good; any other `v` (a page cached before
/// a theme change) gets the current rules with a short lifetime.
pub async fn shared_css_route(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> R {
    let bundle = match load_bundle(&state).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some((css, href)) = &bundle.shared_css else {
        return not_found();
    };
    let current = q
        .get("v")
        .is_some_and(|v| href.strip_prefix("/theme-assets/shared.css?v=") == Some(v.as_str()));
    let cache = if current {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=60"
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, cache),
        ],
        css.clone(),
    )
        .into_response()
}

/// `GET /custom.css` — sanitized author CSS, namespaced under `#vy-site`.
///
/// Always returns 200 so browsers don't log noisy 404s for the `<link>`.
///
/// Pages link it as `/custom.css?v=<hash of the served CSS>`: that URL is
/// cached for good. Any other `v` (a page cached before an edit), or none,
/// gets the current rules for a minute, as before.
pub async fn custom_css_route(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> R {
    let css = state.options_service.custom_css().await.unwrap_or_default();
    let body = if css.is_empty() {
        String::from("/* Vyasa custom CSS — configure via Settings → Appearance */\n")
    } else {
        vyasa_themes::namespace_custom_css(&css)
    };
    // The version pages link (`custom_css_version`) is the hash of this
    // body; whitespace alone is never linked.
    let current = !css.trim().is_empty()
        && q.get("v")
            .is_some_and(|v| served_css_version(&body) == v.as_str());
    let cache = if current {
        IMMUTABLE_CACHE
    } else {
        "public, max-age=60"
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, cache),
        ],
        body,
    )
        .into_response()
}

/// Renders `path` with a theme that is not (necessarily) live — a draft,
/// a candidate the studio has not saved yet, or an installed version being
/// compared. Uncached; real published content.
///
/// # Errors
/// A message describing what failed (a template error names the
/// template), so the studio can show it in place.
pub async fn render_candidate(
    state: &AppState,
    tokens: &serde_json::Value,
    layout: &serde_json::Value,
    templates: Option<&serde_json::Value>,
    assets: Option<&serde_json::Value>,
    path: &str,
    base_theme_id: Option<i64>,
) -> Result<String, String> {
    // The preview links the draft's own assets, so an author sees the
    // stylesheet they are editing rather than the live theme's.
    let mut bundle = bundle_from_docs(
        tokens,
        layout,
        templates,
        assets,
        "preview".to_owned(),
        Vec::new(),
    )?;
    // The draft's rules, not the live theme's file.
    bundle.shared_css = None;
    bundle.served_assets = Vec::new();
    bundle.asset_head = crate::theme_assets::preview_head(state, assets, base_theme_id)?;
    let html = render_path(state, &bundle, path).await?;
    Ok(crate::theme_assets::preview_urls(&html, base_theme_id))
}

/// Renders one entry as it would look with sections and content the editor
/// is holding but has not saved.
///
/// The theme is the live one — this previews the *page*, not a theme
/// candidate — so what comes back is what a visitor would see if the
/// author pressed save. Status is ignored on purpose: an unpublished draft
/// is exactly the thing worth looking at.
///
/// # Errors
/// A message when the post is missing or the theme cannot render it.
pub async fn render_entry_candidate(
    state: &AppState,
    post: &vyasa_db::content_models::PostRow,
    sections: Vec<vyasa_themes::Section>,
    content: &serde_json::Value,
) -> Result<String, String> {
    let bundle = load_bundle(state)
        .await
        .map_err(|_| "no theme activated — activate one to preview".to_owned())?;
    let mut doc: vyasa_core::BlockDocument = serde_json::from_value(content.clone())
        .unwrap_or_else(|_| vyasa_core::BlockDocument::new(Vec::new()));
    crate::plugin_blocks::resolve(state, &mut doc.blocks).await;
    crate::patterns::resolve(state, &mut doc.blocks).await;
    crate::forms::resolve(state, &mut doc.blocks).await;
    let content_html = render_post_blocks(state, post.post_type, &doc.blocks)
        .await
        .map_err(|e| e.to_string())?;
    let page = PageContext {
        title: post.title.clone(),
        post_title: Some(post.title.clone()),
        date: Some(
            post.published_at
                .unwrap_or(post.created_at)
                .format("%b %e, %Y")
                .to_string(),
        ),
        regions_extra: vec![
            ("body".to_owned(), content_html.clone()),
            ("content".to_owned(), content_html),
        ],
        sections,
        ..PageContext::default()
    };
    let template = template_for_post_type(post.post_type);
    render_raw(
        state,
        &bundle,
        template,
        &page,
        Some(post.id),
        true,
        Some(&doc.blocks),
    )
    .await
}

/// Resolves a site path the way the public router does and renders it.
async fn render_path(state: &AppState, bundle: &ThemeBundle, path: &str) -> Result<String, String> {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let segments: Vec<&str> = route.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [] => preview_index(state, bundle).await,
        ["post", slug] => preview_single(state, bundle, PostType::Post, slug).await,
        ["category", slug] => preview_archive(state, bundle, "category", slug).await,
        ["tag", slug] => preview_archive(state, bundle, "tag", slug).await,
        ["search"] => {
            let term = form_field(query, "s").unwrap_or_default();
            preview_search(state, bundle, &term).await
        }
        [slug] => preview_single(state, bundle, PostType::Page, slug).await,
        // A registered custom type's entry, so `single-book.html` can be
        // designed against a real book. Anything else is the 404 template,
        // which is itself worth previewing.
        [first, slug] => {
            if crate::entry_fields::served_type(&state.plugin_surface, &state.pool, first)
                .await
                .is_some()
            {
                match PostType::parse(first) {
                    Ok(t) => preview_single(state, bundle, t, slug).await,
                    Err(_) => preview_not_found(state, bundle).await,
                }
            } else {
                preview_not_found(state, bundle).await
            }
        }
        _ => preview_not_found(state, bundle).await,
    }
}

async fn preview_index(state: &AppState, bundle: &ThemeBundle) -> Result<String, String> {
    let filter = PostFilter {
        status: Some(PostStatus::Published),
        limit: u32::try_from(PAGE_SIZE).unwrap_or(u32::MAX),
        readable_types: crate::policy::readable_custom_types(state, None).await,
        ..PostFilter::default()
    };
    let rows = state.posts.list(&filter).await.map_err(|e| e.to_string())?;
    let page = PageContext {
        title: "Home".into(),
        posts: cards(state, &page_meta::SiteContext::load(state, "").await, &rows).await,
        pagination_page: 1,
        pagination_next: (!rows.is_empty()).then(|| "/?page=2".to_owned()),
        ..PageContext::default()
    };
    render_raw(state, bundle, TemplateType::Index, &page, None, true, None).await
}

async fn preview_single(
    state: &AppState,
    bundle: &ThemeBundle,
    t: PostType,
    slug: &str,
) -> Result<String, String> {
    let Ok(post) = state.posts.get_by_slug(t, slug).await else {
        return preview_not_found(state, bundle).await;
    };
    if !matches!(post.status, PostStatus::Published) {
        return preview_not_found(state, bundle).await;
    }
    let mut doc: vyasa_core::BlockDocument = serde_json::from_value(post.content.clone())
        .unwrap_or_else(|_| vyasa_core::BlockDocument::new(Vec::new()));
    crate::plugin_blocks::resolve(state, &mut doc.blocks).await;
    crate::patterns::resolve(state, &mut doc.blocks).await;
    crate::forms::resolve(state, &mut doc.blocks).await;
    let content_html = render_post_blocks(state, post.post_type, &doc.blocks)
        .await
        .map_err(|e| e.to_string())?;
    let page = PageContext {
        title: post.title.clone(),
        post_title: Some(post.title.clone()),
        date: Some(
            post.published_at
                .unwrap_or(post.created_at)
                .format("%b %e, %Y")
                .to_string(),
        ),
        regions_extra: vec![
            ("body".to_owned(), content_html.clone()),
            ("content".to_owned(), content_html),
        ],
        sections: sections_for_entry(state, bundle, &post).await,
        post_type_slug: match post.post_type {
            PostType::Custom(t) => Some(t.to_owned()),
            _ => None,
        },
        entry: Some(entry_context(state, &post).await),
        entry_slug: Some(post.slug.clone()),
        ..PageContext::default()
    };
    let template = template_for_post_type(post.post_type);
    render_raw(
        state,
        bundle,
        template,
        &page,
        Some(post.id),
        true,
        Some(&doc.blocks),
    )
    .await
}

async fn preview_archive(
    state: &AppState,
    bundle: &ThemeBundle,
    taxonomy: &str,
    slug: &str,
) -> Result<String, String> {
    let tax = if taxonomy == "tag" {
        vyasa_db::content_models::Taxonomy::Tag
    } else {
        vyasa_db::content_models::Taxonomy::Category
    };
    let terms_repo = vyasa_db::repo::TermsRepo::new(state.pool.clone());
    let Ok(term) = terms_repo.get_by_slug(tax, slug).await else {
        return preview_not_found(state, bundle).await;
    };
    let filter = PostFilter {
        status: Some(PostStatus::Published),
        term_id: Some(term.id),
        limit: u32::try_from(PAGE_SIZE).unwrap_or(u32::MAX),
        readable_types: crate::policy::readable_custom_types(state, None).await,
        ..PostFilter::default()
    };
    let rows = state.posts.list(&filter).await.map_err(|e| e.to_string())?;
    let page = PageContext {
        title: format!("{} — {taxonomy}", term.name),
        archive_title: Some(term.name.clone()),
        posts: cards(state, &page_meta::SiteContext::load(state, "").await, &rows).await,
        pagination_page: 1,
        ..PageContext::default()
    };
    render_raw(
        state,
        bundle,
        TemplateType::Archive,
        &page,
        None,
        true,
        None,
    )
    .await
}

async fn preview_search(
    state: &AppState,
    bundle: &ThemeBundle,
    term: &str,
) -> Result<String, String> {
    let filter = PostFilter {
        status: Some(PostStatus::Published),
        search: Some(term.to_owned()).filter(|t| !t.is_empty()),
        limit: u32::try_from(PAGE_SIZE).unwrap_or(u32::MAX),
        readable_types: crate::policy::readable_custom_types(state, None).await,
        ..PostFilter::default()
    };
    let rows = state.posts.list(&filter).await.map_err(|e| e.to_string())?;
    let page = PageContext {
        title: format!("Search: {term}"),
        archive_title: Some(term.to_owned()),
        posts: cards(state, &page_meta::SiteContext::load(state, "").await, &rows).await,
        ..PageContext::default()
    };
    render_raw(state, bundle, TemplateType::Search, &page, None, true, None).await
}

async fn preview_not_found(state: &AppState, bundle: &ThemeBundle) -> Result<String, String> {
    let page = PageContext {
        title: "Not found".into(),
        ..PageContext::default()
    };
    render_raw(
        state,
        bundle,
        TemplateType::NotFound,
        &page,
        None,
        true,
        None,
    )
    .await
}

/// `GET /preview/theme/{id}?path=/post/hello` — renders any site path
/// with an installed-but-not-live theme version. Never cached.
///
/// Needs a session with `ManageThemes`; anyone else gets the same 404 an
/// unknown path would, so the route does not reveal which drafts exist.
pub async fn preview_theme(
    State(state): State<AppState>,
    Path(theme_id): Path<i64>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    crate::middleware::MaybePrincipal(principal): crate::middleware::MaybePrincipal,
) -> R {
    let allowed = principal
        .as_ref()
        .is_some_and(|p| p.ensure(vyasa_core::user::Capability::ManageThemes).is_ok());
    if !allowed {
        return missing(&state).await;
    }
    let Ok(row) = state.themes.get(theme_id).await else {
        return missing(&state).await;
    };
    let path = params.get("path").map_or("/", String::as_str);
    match render_candidate(
        &state,
        &row.tokens,
        &row.layout,
        row.templates.as_ref(),
        row.assets.as_ref(),
        path,
        Some(theme_id),
    )
    .await
    {
        Ok(html) => preview_response(html),
        Err(message) => (StatusCode::UNPROCESSABLE_ENTITY, message).into_response(),
    }
}

/// A preview page: marked as such and never cached by anything in between.
#[must_use]
pub fn preview_response(html: String) -> R {
    let mut resp = Html(html).into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-vyasa-preview"),
        header::HeaderValue::from_static("1"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    resp
}

/// A response whose URL names its exact bytes: kept for a year, never
/// revalidated.
const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";

/// `GET /theme-assets/images/…` and `/theme-assets/fonts/…` — a file the
/// active theme bundles. A plain URL names a path, not a version, so a
/// theme switch must show through: a minute of cache, then a cheap ETag
/// revalidation. Pages link the file as `?v=<hash prefix>`
/// (`vyasa_themes::asset_urls`); when that names the bytes served, the
/// response is [`IMMUTABLE_CACHE`]. SVG is a document: it gets a policy
/// that runs no script.
const THEME_FILE_CACHE: &str = "public, max-age=60, must-revalidate";

async fn theme_file(
    state: &AppState,
    path: &str,
    req_headers: &HeaderMap,
    version: Option<i64>,
    query: Option<&str>,
) -> R {
    let row = if let Some(id) = version {
        if !vyasa_themes::package::valid_bundled_path(path) {
            return StatusCode::NOT_FOUND.into_response();
        }
        state.themes.file(id, path).await.ok().flatten()
    } else {
        crate::theme_assets::lookup_file(state, path).await
    };
    let Some(row) = row else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let file_cache = if version.is_some() {
        "private, no-store"
    } else if query
        .and_then(|q| q.strip_prefix("v="))
        .is_some_and(|v| crate::theme_assets::names_file(v, &row.sha256))
    {
        IMMUTABLE_CACHE
    } else {
        THEME_FILE_CACHE
    };
    let etag = format!("\"{}\"", row.sha256);
    if matches!(
        cache::evaluate_if_none_match(
            req_headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok()),
            &etag,
        ),
        cache::ConditionalGet::NotModified
    ) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::CACHE_CONTROL, file_cache),
                (header::ETAG, etag.as_str()),
            ],
        )
            .into_response();
    }
    let mut headers = axum::http::HeaderMap::new();
    let put = |headers: &mut axum::http::HeaderMap, name: &'static str, value: String| {
        if let Ok(v) = header::HeaderValue::from_str(&value) {
            headers.insert(axum::http::HeaderName::from_static(name), v);
        }
    };
    put(&mut headers, "content-type", row.content_type.clone());
    put(&mut headers, "etag", etag);
    put(&mut headers, "cache-control", file_cache.to_owned());
    put(&mut headers, "x-content-type-options", "nosniff".to_owned());
    if row.content_type == "image/svg+xml" {
        put(
            &mut headers,
            "content-security-policy",
            "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_owned(),
        );
    }
    (StatusCode::OK, headers, row.bytes).into_response()
}

/// The scripts bundled into the binary, `components.js` and
/// `theme-toggle.js`, with the cache policy their `?v=` query earns.
fn bundled_script(file: &str, raw_query: Option<&str>) -> Option<R> {
    if file == "components.js" {
        // Pages link it as `?v=<hash of the script>` (added on the finished
        // page), so that URL never changes meaning; a bare URL, or a hash
        // from an older build, stays revalidated.
        let current = raw_query.and_then(|q| q.strip_prefix("v="))
            == Some(vyasa_themes::asset_urls::components_js_version());
        let cache = if current {
            IMMUTABLE_CACHE
        } else {
            "public, max-age=0, must-revalidate"
        };
        return Some(
            (
                [
                    (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                    (header::CACHE_CONTROL, cache),
                ],
                vyasa_themes::sections::COMPONENTS_JS,
            )
                .into_response(),
        );
    }
    if file == "theme-toggle.js" {
        // Linked as `?v=<hash of the script>`, so that URL never changes
        // meaning; a bare URL, or another build's hash, stays revalidated.
        let current = raw_query.and_then(|q| q.strip_prefix("v="))
            == Some(vyasa_themes::asset_urls::theme_toggle_js_version());
        let cache = if current {
            IMMUTABLE_CACHE
        } else {
            "public, max-age=0, must-revalidate"
        };
        return Some(
            (
                [
                    (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                    (header::CACHE_CONTROL, cache),
                ],
                vyasa_themes::sections::THEME_TOGGLE_JS,
            )
                .into_response(),
        );
    }
    None
}

/// `GET /theme-assets/{file}` — the active theme's own CSS or JS.
///
/// The file name carries a content hash, so the URL changes whenever the
/// bytes do and the response can be cached indefinitely.
pub async fn theme_asset(
    State(state): State<AppState>,
    Path(file): Path<String>,
    RawQuery(raw_query): RawQuery,
    req_headers: HeaderMap,
    crate::middleware::MaybePrincipal(principal): crate::middleware::MaybePrincipal,
) -> R {
    if let Some(script) = bundled_script(&file, raw_query.as_deref()) {
        return script;
    }
    if let Some(name) = file.strip_prefix("preview/") {
        let allowed = principal
            .as_ref()
            .is_some_and(|p| p.ensure(vyasa_core::user::Capability::ManageThemes).is_ok());
        if !allowed {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Some(asset) = state.preview_assets.get(name) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return (
            [
                (header::CONTENT_TYPE, asset.content_type),
                (header::CACHE_CONTROL, "private, no-store"),
            ],
            asset.body,
        )
            .into_response();
    }
    if let Some(rest) = file.strip_prefix("version/") {
        let allowed = principal
            .as_ref()
            .is_some_and(|p| p.ensure(vyasa_core::user::Capability::ManageThemes).is_ok());
        if !allowed {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Some((id, path)) = rest.split_once('/') else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let Ok(id) = id.parse::<i64>() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if let Some(name) = path.strip_prefix("preview-") {
            let Some(asset) = state.preview_assets.get(name) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            return (
                [
                    (header::CONTENT_TYPE, asset.content_type),
                    (header::CACHE_CONTROL, "private, no-store"),
                ],
                asset.body,
            )
                .into_response();
        }
        return theme_file(&state, path, &req_headers, Some(id), None).await;
    }
    // A path with a directory is a bundled picture or font
    // (`images/hero.jpg`); the flat form is the content-addressed
    // stylesheet or script.
    if file.contains('/') {
        return theme_file(&state, &file, &req_headers, None, raw_query.as_deref()).await;
    }
    let Some((hash, ext)) = file.rsplit_once('.') else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if hash.is_empty() || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // From the bundle the page was rendered with: the hash and the body
    // come from the same snapshot of the theme's files.
    let bundle = match active_bundle(&state).await {
        Ok(Some(b)) => b,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(r) => return r,
    };
    // The exact hash is immutable. Another hash of the same kind is a page
    // rendered before a theme file changed (a render in flight during the
    // purge, or an edge copy of the HTML): it gets today's body under the
    // short policy, as an old `?v=` of custom.css does, never a 404.
    let (served, cache_control) = match crate::theme_assets::find(&bundle.served_assets, hash, ext)
    {
        Some(s) => (s, "public, max-age=31536000, immutable"),
        None => match crate::theme_assets::find_kind(&bundle.served_assets, ext) {
            Some(s) => (s, "public, max-age=60"),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    let asset = served.asset.clone();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, asset.content_type),
            (header::CACHE_CONTROL, cache_control),
            (
                axum::http::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
        ],
        asset.body,
    )
        .into_response()
}

#[cfg(test)]
mod bundle_cache_tests {
    use super::{bundle_from_docs, BundleCache};

    fn bundle(version: &str) -> std::sync::Arc<super::ThemeBundle> {
        let tokens = serde_json::to_value(vyasa_themes::TokenSet::default()).unwrap();
        let layout = serde_json::to_value(vyasa_themes::Layout::default()).unwrap();
        std::sync::Arc::new(
            bundle_from_docs(&tokens, &layout, None, None, version.to_owned(), Vec::new()).unwrap(),
        )
    }

    #[test]
    fn a_bundle_built_before_a_clear_is_not_kept() {
        let c = BundleCache::default();
        let g = c.generation();
        c.clear();
        c.put(g, bundle("t-v1"));
        assert!(
            c.get("t-v1").is_none(),
            "built from files read before the clear"
        );
        let g = c.generation();
        c.put(g, bundle("t-v1"));
        assert!(c.get("t-v1").is_some());
        assert!(c.get("t-v2").is_none());
    }
}

#[cfg(test)]
mod custom_css_version_tests {
    use super::{custom_css_version, served_css_version};

    #[test]
    fn the_version_follows_the_served_bytes() {
        let css = "body { color: teal; }";
        let served = vyasa_themes::namespace_custom_css(css);
        assert_ne!(served, css, "the route serves namespaced rules");
        assert_eq!(custom_css_version(css), Some(served_css_version(&served)));
        assert_ne!(
            custom_css_version(css),
            Some(served_css_version(css)),
            "not the stored bytes"
        );
        assert_eq!(custom_css_version(" \n"), None);
    }
}

#[cfg(test)]
mod canonical_entry_path_tests {
    use super::canonical_entry_path;

    #[test]
    fn a_trailing_slash_is_dropped() {
        assert_eq!(
            canonical_entry_path("docs", "engine/next/").as_deref(),
            Some("/docs/engine/next")
        );
    }

    #[test]
    fn a_dotted_version_segment_becomes_its_stored_slug() {
        assert_eq!(
            canonical_entry_path("docs", "engine/0.2/sql/functions").as_deref(),
            Some("/docs/engine/0-2/sql/functions")
        );
    }

    #[test]
    fn a_canonical_path_is_unchanged() {
        assert_eq!(
            canonical_entry_path("docs", "engine/next").as_deref(),
            Some("/docs/engine/next")
        );
    }
}

#[cfg(test)]
mod card_image_tests {
    use super::{card_image, featured_media_id};
    use vyasa_db::content_models::{MediaRow, MediaStorage};

    fn media(width: Option<i32>, height: Option<i32>, derivatives: serde_json::Value) -> MediaRow {
        MediaRow {
            id: 42,
            owner_id: 1,
            file_name: "card.png".into(),
            mime: "image/png".into(),
            byte_size: 10,
            storage: MediaStorage::Local,
            path: "1/1/card.png".into(),
            width,
            height,
            blurhash: Some("LEHV6n".into()),
            alt: Some("A card".into()),
            trashed_at: None,
            caption: None,
            derivatives,
            created_at: chrono::Utc::now(),
            sha256: None,
            focal_x: None,
            focal_y: None,
        }
    }

    #[test]
    fn the_medium_rendition_is_used_with_its_own_size() {
        let img = card_image(&media(
            Some(1200),
            Some(630),
            serde_json::json!({"medium": {"path": "1/1/medium_card.png", "width": 768}}),
        ));
        assert_eq!(img.url, "/api/v1/media/42/raw?variant=medium");
        assert_eq!((img.width, img.height), (Some(768), Some(403)));
        assert_eq!(img.alt, "A card");
        assert_eq!(img.blurhash.as_deref(), Some("LEHV6n"));
    }

    #[test]
    fn the_srcset_offers_each_rendition_up_to_the_card_cap() {
        let img = card_image(&media(
            Some(1600),
            Some(840),
            serde_json::json!({
                "large": {"path": "1/1/large_card.png", "width": 1280},
                "medium": {"path": "1/1/medium_card.png", "width": 768},
                "thumb": {"path": "1/1/thumb_card.png", "width": 320},
            }),
        ));
        // Neither the 1,280 px rendition nor the original: a phone at
        // density 3 would take them over today's 768.
        assert_eq!(
            img.srcset,
            "/api/v1/media/42/raw?variant=thumb 320w, \
             /api/v1/media/42/raw?variant=medium 768w"
        );
        assert_eq!(img.sizes, vyasa_themes::CARD_IMAGE_SIZES);
    }

    #[test]
    fn an_original_narrower_than_the_cap_is_offered_at_its_own_width() {
        let img = card_image(&media(
            Some(600),
            Some(400),
            serde_json::json!({"thumb": {"path": "1/1/thumb_card.png", "width": 320}}),
        ));
        assert_eq!(
            img.srcset,
            "/api/v1/media/42/raw?variant=thumb 320w, /api/v1/media/42/raw 600w"
        );
    }

    #[test]
    fn only_renditions_the_upload_has_are_named() {
        // Only `medium` made so far (or an upload with only that one):
        // no `thumb` or `large` URL that would serve the original under a
        // wrong `w`.
        let m = media(
            Some(1200),
            Some(630),
            serde_json::json!({"medium": {"path": "1/1/medium_card.png", "width": 768}}),
        );
        assert_eq!(super::card_srcset(&m), "");
        let m = media(
            Some(700),
            Some(400),
            serde_json::json!({"medium": {"path": "1/1/medium_card.png", "width": 500}}),
        );
        assert_eq!(
            super::card_srcset(&m),
            "/api/v1/media/42/raw?variant=medium 500w, /api/v1/media/42/raw 700w"
        );
        // An SVG has no renditions and no stored size.
        assert_eq!(
            super::card_srcset(&media(None, None, serde_json::json!({}))),
            ""
        );
    }

    #[test]
    fn one_candidate_is_no_srcset() {
        let img = card_image(&media(Some(300), Some(200), serde_json::json!({})));
        assert_eq!((img.srcset.as_str(), img.sizes.as_str()), ("", ""));
        // An original no wider than its rendition is not offered twice.
        let img = card_image(&media(
            Some(768),
            Some(400),
            serde_json::json!({"medium": {"width": 768}}),
        ));
        assert_eq!(img.srcset, "");
    }

    #[test]
    fn without_a_rendition_the_original_and_its_size_are_used() {
        let img = card_image(&media(Some(300), Some(200), serde_json::json!({})));
        assert_eq!(img.url, "/api/v1/media/42/raw");
        assert_eq!((img.width, img.height), (Some(300), Some(200)));
    }

    #[test]
    fn an_unknown_original_size_leaves_the_height_unknown() {
        let img = card_image(&media(
            None,
            None,
            serde_json::json!({"medium": {"width": 768}}),
        ));
        assert_eq!((img.width, img.height), (Some(768), None));
    }

    #[test]
    fn a_featured_id_is_read_as_a_string_or_a_number() {
        assert_eq!(
            featured_media_id(&(serde_json::json!({"featured_media_id": "7"}))),
            Some(7)
        );
        assert_eq!(
            featured_media_id(&(serde_json::json!({"featured_media_id": 8}))),
            Some(8)
        );
        assert_eq!(
            featured_media_id(&(serde_json::json!({"featured_media_id": ""}))),
            None
        );
        assert_eq!(featured_media_id(&(serde_json::json!({}))), None);
    }

    #[test]
    fn figure_srcset_reaches_large_without_exceeding_max() {
        let large = media(
            Some(2400),
            Some(1350),
            serde_json::json!({
                "large": {"path": "1/1/large_card.png", "width": 1280},
                "medium": {"path": "1/1/medium_card.png", "width": 768},
                "thumb": {"path": "1/1/thumb_card.png", "width": 320},
            }),
        );
        assert_eq!(
            super::media_srcset(&large, super::figure_max_width()),
            "/api/v1/media/42/raw?variant=thumb 320w, \
             /api/v1/media/42/raw?variant=medium 768w, \
             /api/v1/media/42/raw?variant=large 1280w"
        );
        let small = media(
            Some(500),
            Some(300),
            serde_json::json!({"thumb": {"path": "1/1/thumb_card.png", "width": 320}}),
        );
        assert_eq!(
            super::media_srcset(&small, super::figure_max_width()),
            "/api/v1/media/42/raw?variant=thumb 320w, /api/v1/media/42/raw 500w"
        );
    }

    fn test_state(db: &vyasa_testkit::TestDb) -> (super::AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = vyasa_common::VyasaConfig {
            secret_key: None,
            database_url: vyasa_common::Secret::new("postgres://dummy".to_owned()),
            bind_addr: "127.0.0.1:0".to_owned(),
            media_dir: dir.path().join("media"),
            index_dir: dir.path().join("index"),
            registry_dir: dir.path().join("registry"),
            run_dir: dir.path().join(".run"),
            debug: true,
            package_trusted_keys: Vec::new(),
            plugin_quotas: Vec::new(),
            marketplace: vyasa_common::config::SourceConfig::default(),
            updates: vyasa_common::config::SourceConfig::default(),
            db: vyasa_common::DbConfig {
                max_connections: 4,
                acquire_timeout_secs: 5,
                statement_timeout_secs: 30,
            },
            log: vyasa_common::LogConfig::default(),
            jobs: vyasa_common::JobsConfig::default(),
            ai: vyasa_common::AiConfig::default(),
            smtp: None,
            cdn: None,
            storage: None,
            trusted_proxies: Vec::new(),
            trust_cf_connecting_ip: false,
            csp_cloudflare_web_analytics: false,
            social_card_cache_bytes: vyasa_common::config::DEFAULT_SOCIAL_CARD_CACHE_BYTES,
            docs_bundles: None,
            docs_release_prefixes: Vec::new(),
            cms_assistant: false,
            cms_freshness: false,
            demo: vyasa_common::config::DemoConfig::default(),
        };
        (super::AppState::new(cfg, db.pool().clone()), dir)
    }

    #[test]
    fn the_edge_keeps_no_page_past_the_moment_it_changes() {
        let seconds = |edge, left: Option<i64>| {
            let at = left.map(|s| chrono::Utc::now() + chrono::Duration::seconds(s));
            let header = super::cache_control_for(edge, at);
            let value = |name: &str| -> Option<u64> {
                let rest = header.split_once(name)?.1;
                rest.split(',').next()?.parse().ok()
            };
            (value("s-maxage="), value("stale-while-revalidate="))
        };
        assert_eq!(seconds(300, None), (Some(300), Some(3_000)));
        assert_eq!(seconds(300, Some(86_400)), (Some(300), Some(3_000)));
        let (fresh, stale) = seconds(300, Some(1_000));
        assert_eq!(fresh, Some(300));
        assert!((690..=700).contains(&stale.unwrap()), "{stale:?}");
        let (fresh, stale) = seconds(300, Some(100));
        assert!((90..=100).contains(&fresh.unwrap()), "{fresh:?}");
        assert_eq!(stale, Some(0));
        for left in [None, Some(100)] {
            assert_eq!(seconds(0, left), (None, None));
        }
        assert_eq!(seconds(300, Some(-5)), (None, None));
    }

    #[test]
    fn docs_post_type_rule_matches_doc_only() {
        assert!(super::is_docs_post_type("doc"));
        for other in ["post", "page", "block", "note", "docs", ""] {
            assert!(!super::is_docs_post_type(other), "{other}");
        }
    }

    #[tokio::test]
    async fn a_page_with_a_timed_block_is_cached_until_the_block_changes() {
        let db = vyasa_testkit::TestDb::new().await;
        let (state, _dir) = test_state(&db);
        let until = chrono::Utc::now() + chrono::Duration::seconds(100);
        let block = |kind, attrs, children| vyasa_core::block::Block {
            kind,
            plugin_kind: None,
            attrs,
            children,
        };
        let text = block(
            vyasa_core::block::BlockKind::Paragraph,
            serde_json::json!({"text": "Open day"}),
            vec![],
        );
        let blocks = vec![block(
            vyasa_core::block::BlockKind::Timed,
            serde_json::json!({"until": until.to_rfc3339()}),
            vec![text],
        )];
        // The second visitor gets the kept page, whose lifetime ends as soon.
        for visit in ["rendered", "from the cache"] {
            let response = super::respond_cached_with_edge(
                &state,
                &axum::http::HeaderMap::new(),
                Some("timed-page".to_owned()),
                Some(300),
                async {
                    assert_eq!(visit, "rendered", "the page was not kept");
                    Ok(super::render_post_blocks(
                        &state,
                        vyasa_db::content_models::PostType::Post,
                        &blocks,
                    )
                    .await
                    .unwrap())
                },
            )
            .await;
            let header = response.headers()["cache-control"].to_str().unwrap();
            let (_, edge) = header.split_once("s-maxage=").expect(header);
            let (fresh, grace) = edge.split_once(", stale-while-revalidate=").unwrap();
            let fresh: u64 = fresh.parse().unwrap();
            assert!((60..=100).contains(&fresh), "{visit}: {header}");
            assert_eq!(grace, "0", "{visit}");
        }
    }

    #[tokio::test]
    async fn small_upload_figure_and_gallery_omit_nonexistent_large_srcset() {
        let db = vyasa_testkit::TestDb::new().await;
        let users = vyasa_db::repo::UsersRepo::new(db.pool().clone());
        let media_repo = vyasa_db::repo::MediaRepo::new(db.pool().clone());
        let pw = vyasa_core::user::password::hash_password("pw-secret-1").unwrap();
        users
            .insert(&vyasa_db::repo::NewUser {
                id: 97_101,
                email: "figure@example.test",
                username: "figureauthor",
                display_name: "Figure Author",
                password_hash: Some(&pw),
                role: vyasa_db::models::Role::Author,
                bio: "",
            })
            .await
            .unwrap();
        let row = media_repo
            .insert(&vyasa_db::repo::NewMedia {
                id: 97_102,
                owner_id: 97_101,
                file_name: "small.png",
                mime: "image/png",
                byte_size: 1024,
                storage: vyasa_db::content_models::MediaStorage::Local,
                path: "102/97102/small.png",
                width: Some(500),
                height: Some(300),
                blurhash: None,
                alt: Some("small diagram"),
                caption: None,
                derivatives: serde_json::json!({
                    "thumb": {"path": "102/97102/thumb_small.png", "width": 320}
                }),
                sha256: None,
            })
            .await
            .unwrap();

        let (state, _dir) = test_state(&db);
        let id = row.id;
        let blocks = vec![
            vyasa_core::block::Block {
                kind: vyasa_core::block::BlockKind::Image,
                plugin_kind: None,
                attrs: serde_json::json!({
                    "mediaId": id,
                    "alt": "small figure"
                }),
                children: vec![],
            },
            vyasa_core::block::Block {
                kind: vyasa_core::block::BlockKind::Gallery,
                plugin_kind: None,
                attrs: serde_json::json!({}),
                children: vec![vyasa_core::block::Block {
                    kind: vyasa_core::block::BlockKind::Image,
                    plugin_kind: None,
                    attrs: serde_json::json!({
                        "url": format!("/api/v1/media/{id}/raw"),
                        "alt": "small gallery tile"
                    }),
                    children: vec![],
                }],
            },
        ];

        let html =
            super::render_post_blocks(&state, vyasa_db::content_models::PostType::Post, &blocks)
                .await
                .unwrap();
        let expected_srcset = format!(
            "srcset=\"/api/v1/media/{id}/raw?variant=thumb 320w, /api/v1/media/{id}/raw 500w\""
        );
        assert!(html.contains(&expected_srcset), "{html}");
        assert!(!html.contains("variant=large"), "{html}");
        assert!(!html.contains("variant=medium"), "{html}");

        let heading_blocks = vec![vyasa_core::block::Block {
            kind: vyasa_core::block::BlockKind::Heading,
            plugin_kind: None,
            attrs: serde_json::json!({"level": 2, "text": "Comments"}),
            children: vec![],
        }];
        let post_html = super::render_post_blocks(
            &state,
            vyasa_db::content_models::PostType::Post,
            &heading_blocks,
        )
        .await
        .unwrap();
        assert_eq!(
            post_html,
            "<h2 class=\"vy-h\" id=\"vy-h-1\">Comments</h2>\n"
        );
        let doc_html = super::render_post_blocks(
            &state,
            vyasa_db::content_models::PostType::Custom("doc"),
            &heading_blocks,
        )
        .await
        .unwrap();
        assert_eq!(
            doc_html,
            "<h2 class=\"vy-h\" id=\"comments\"><span class=\"vy-h-anchor\" id=\"vy-h-1\" aria-hidden=\"true\"></span>Comments</h2>\n"
        );
    }
}

#[cfg(test)]
mod search_excerpt_tests {
    use chrono::Utc;
    use vyasa_db::content_models::{PostRow, PostStatus, PostType};
    use vyasa_themes::Engine;

    use super::{escape_text, page_meta};

    fn row(id: i64, excerpt: Option<&str>, block_text: &str) -> PostRow {
        let now = Utc::now();
        PostRow {
            id,
            post_type: PostType::Custom("doc"),
            status: PostStatus::Published,
            slug: format!("doc-{id}"),
            title: format!("Doc {id}"),
            content: serde_json::json!({
                "schema_version": 1,
                "blocks": [{"kind": "paragraph", "attrs": {"text": block_text}}]
            }),
            layout: None,
            excerpt: excerpt.map(str::to_owned),
            author_id: 1,
            parent_id: None,
            meta: serde_json::json!({}),
            password_hash: None,
            sticky: false,
            published_at: Some(now),
            scheduled_for: None,
            created_at: now,
            updated_at: now,
            lang: String::new(),
            translation_group: None,
            path: None,
            position: 0,
        }
    }

    #[test]
    fn search_renders_excerpts_without_literal_code_or_live_tags() {
        let derived = row(
            1,
            None,
            "One agent (<code>x</code>) on `y` &amp; <script>alert(1)</script>.",
        );
        let explicit = row(
            2,
            Some("Run <code>x</code> and `y` & <script>alert(2)</script>."),
            "",
        );
        let escaped_code_text = row(3, None, "Literal <code>&lt;b&gt;tag&lt;/b&gt;</code>");
        let literal_angles = row(4, None, "Checks a < b, 1<2, and trailing <");

        let posts: Vec<serde_json::Value> = [derived, explicit, escaped_code_text, literal_angles]
            .into_iter()
            .map(|r| {
                serde_json::json!({
                    "title": r.title,
                    "url": format!("/docs/{}", r.slug),
                    "excerpt": escape_text(&page_meta::excerpt_for(&r)),
                    "snippet": "",
                    "date": "2026-12-11",
                })
            })
            .collect();

        let engine = Engine::builtin().expect("builtin engine");
        let html = engine
            .render_json(
                "search.html",
                &serde_json::json!({
                    "site": {"name": "Site", "tagline": "", "lang": "en"},
                    "page": {
                        "title": "Search",
                        "archive_title": "agents",
                        "direction": "ltr",
                        "tokens_css": "",
                    },
                    "posts": posts,
                    "pagination": {},
                    "regions": {
                        "header": "", "nav": "",
                        "sidebar_left": "", "sidebar_right": "",
                        "content": "", "footer": "",
                    },
                }),
            )
            .expect("renders");

        assert!(
            html.contains("One agent (x) on `y` &amp; alert(1)."),
            "{html}"
        );
        assert!(html.contains("Run x and `y` &amp; alert(2)."), "{html}");
        assert!(html.contains("Literal &lt;b&gt;tag&lt;/b&gt;"), "{html}");
        assert!(
            html.contains("Checks a &lt; b, 1&lt;2, and trailing &lt;"),
            "{html}"
        );
        assert!(
            !html.contains("&lt;code&gt;"),
            "escaped <code> in HTML: {html}"
        );
        assert!(!html.contains("&amp;lt;"), "double-escaped html: {html}");
        assert!(
            !html.contains("&amp;amp;"),
            "double-escaped ampersand: {html}"
        );
        assert!(
            !html.contains("<code>"),
            "live <code> tag from user text: {html}"
        );
        assert!(
            !html.contains("<b>"),
            "live <b> tag from escaped user text: {html}"
        );
        assert!(!html.contains("<script>"), "live <script> tag: {html}");
    }
}
