//! Keeps the render cache honest.
//!
//! The cache was implemented and tested but left disabled, because nothing
//! purged it when content changed — serving a stale page is worse than
//! rendering every request. The purge logic already existed in
//! `CacheService::apply_domain_event`; what was missing was something to call
//! it.
//!
//! This subscribes to the same domain event bus the search indexer uses, so
//! every publish, edit, trash, restore, delete or new comment drops the pages
//! it could have changed. Theme activation and option writes purge directly
//! at their call sites, since those are not post events.

use std::sync::Arc;

use vyasa_core::events;

use crate::cdn::Purger;
use crate::render_cache::RenderCache;
use crate::state::AppState;

/// Subscribes to domain events and purges affected pages for the life of the
/// process. Runs with or without the render cache: the edge and the social
/// card URLs need purging either way, and starting it always means turning
/// cards on needs no restart.
pub fn spawn(state: &AppState) {
    let cache = state.render_cache.clone();
    let sitemap_cache = std::sync::Arc::clone(&state.sitemap_cache);
    let cards = std::sync::Arc::clone(&state.social_cards);
    let themes = state.themes.clone();
    let theme_bundle = state.theme_bundle.clone();
    let plugin_surface = std::sync::Arc::clone(&state.plugin_surface);
    let docs_bundles_enabled = state.docs_bundles.is_some();
    let purger = std::sync::Arc::clone(&state.cdn);
    let posts = state.posts.clone();
    let queries = std::sync::Arc::clone(&state.content_queries);
    let options = state.options_service.clone();
    let repo = vyasa_db::repo::PostsRepo::new(state.pool.clone());
    let mut rx = events::subscribe();

    tokio::spawn(async move {
        while let Some(first) = recv_or_recover_lag(
            &mut rx,
            queries.as_ref(),
            cache.as_ref(),
            Some(&sitemap_cache),
            &purger,
        )
        .await
        {
            let mut batch = vec![first];
            let mut lagged = false;
            while batch.len() < 256 {
                match rx.try_recv() {
                    Ok(ev) => batch.push(ev),
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                        tracing::warn!("cache invalidator lagged {n} events; purging everything");
                        lagged = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            if batch.iter().any(|ev| {
                matches!(
                    ev,
                    events::Event::Published(_)
                        | events::Event::Updated(_)
                        | events::Event::Trashed(_)
                        | events::Event::Restored(_)
                        | events::Event::Deleted(_)
                        | events::Event::OptionChanged(_)
                )
            }) {
                sitemap_cache.invalidate();
            }
            let mut edge_inputs = Vec::with_capacity(batch.len());
            for event in &batch {
                let linked = match post_id_of(event) {
                    Some(id) => linked_entries(&repo, id).await,
                    None => Some(Vec::new()),
                };
                if let Some(cache) = &cache {
                    purge(
                        cache,
                        &themes,
                        &posts,
                        event,
                        queries.as_ref(),
                        linked.as_deref(),
                    )
                    .await;
                }
                edge_inputs.push((event, linked.unwrap_or_default()));
            }
            // The edge holds its own copy, so the same event has to reach
            // it — otherwise turning on `edge_cache_seconds` would mean a
            // correction sits behind a stale page until the TTL expires.
            // Read per batch, not once: the site address is an option an
            // operator can change while the process runs.
            let base_url = options.site_url().await.ok();
            let pattern = options.permalink_pattern().await.unwrap_or_else(|_| {
                vyasa_core::options::PermalinkPattern(
                    vyasa_core::options::PermalinkPattern::DEFAULT.into(),
                )
            });
            purge_edge_batch(
                &purger,
                &posts,
                &themes,
                &theme_bundle,
                &plugin_surface,
                docs_bundles_enabled,
                &cards,
                &edge_inputs,
                base_url.as_deref(),
                &pattern,
            )
            .await;
            if lagged {
                recover_lag(
                    queries.as_ref(),
                    cache.as_ref(),
                    Some(&sitemap_cache),
                    &purger,
                )
                .await;
            }
        }
    });
}

async fn recover_lag(
    queries: &dyn vyasa_themes::ContentQueries,
    cache: Option<&Arc<RenderCache>>,
    sitemap: Option<&Arc<crate::public::seo::SitemapCache>>,
    purger: &Arc<dyn Purger>,
) {
    queries.forget_trees();
    if let Some(sitemap) = sitemap {
        sitemap.invalidate();
    }
    if let Some(cache) = cache {
        cache.invalidate_theme();
    }
    purger.purge_all().await;
}

/// Waits for the next domain event from `rx`, recovering from any channel lag
/// before returning. Returns `None` when the channel closes.
///
/// On lag, navigation trees are forgotten before rendered HTML is invalidated:
/// a request arriving between a page purge and a tree drop would re-render the
/// purged page from stale navigation trees and cache it past the tree's TTL.
async fn recv_or_recover_lag(
    rx: &mut tokio::sync::broadcast::Receiver<events::Event>,
    queries: &dyn vyasa_themes::ContentQueries,
    cache: Option<&Arc<RenderCache>>,
    sitemap: Option<&Arc<crate::public::seo::SitemapCache>>,
    purger: &Arc<dyn Purger>,
) -> Option<events::Event> {
    loop {
        match rx.recv().await {
            Ok(event) => return Some(event),
            // Dropped events mean we cannot know what is stale. Purging
            // everything costs a re-render; guessing costs correctness.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("cache invalidator lagged {n} events; purging everything");
                recover_lag(queries, cache, sitemap, purger).await;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
        }
    }
}

/// The entry an event is about, when it is about a post.
fn post_id_of(event: &events::Event) -> Option<i64> {
    match event {
        events::Event::Published(e) => Some(e.post_id),
        events::Event::Updated(e) => Some(e.post_id),
        events::Event::Trashed(e) => Some(e.post_id),
        events::Event::Restored(e) => Some(e.post_id),
        events::Event::Deleted(e) => Some(e.post_id),
        _ => None,
    }
}

/// Whether an event drops every cached single page: any post event on an
/// entry of a hierarchical type, because every page of such a type shows
/// the tree (publishing one doc must refresh the sidebar of all others).
/// Comment events keep the handling `apply_domain_event` gives them.
fn purges_singles(hierarchical: bool, event: &events::Event) -> bool {
    hierarchical && post_id_of(event).is_some()
}

/// The entries whose pages show entry `id` as a neighbour or a related
/// entry: its newer and older neighbours and its related entries (the
/// relation is symmetric enough that these are the pages naming it). Empty
/// for a type whose pages show no such links; `None` when the entry cannot
/// be read (a hard delete), so the caller cannot know which pages name it.
async fn linked_entries(
    repo: &vyasa_db::repo::PostsRepo,
    id: i64,
) -> Option<Vec<vyasa_db::content_models::PostRow>> {
    let post = repo.get(id).await.ok()?;
    if !crate::public::routes::shows_reading_links(post.post_type) {
        return Some(Vec::new());
    }
    let (newer, older) = repo.neighbours(&post).await.ok()?;
    let related = repo
        .related_by_terms(&post, crate::public::routes::RELATED_ON_ENTRY)
        .await
        .ok()?;
    Some(newer.into_iter().chain(older).chain(related).collect())
}

async fn purge(
    cache: &Arc<RenderCache>,
    themes: &vyasa_db::repo::themes::ThemesRepo,
    posts: &vyasa_core::post::PostService,
    event: &events::Event,
    queries: &dyn vyasa_themes::ContentQueries,
    linked: Option<&[vyasa_db::content_models::PostRow]>,
) {
    // Cache keys are namespaced by the active theme version, so a purge needs
    // to know which namespace to sweep. If the theme cannot be read there is
    // no safe partial answer — drop everything.
    match themes.get_active().await {
        Ok(Some(active)) => {
            let namespace = crate::render_cache::theme_namespace(&active.name, active.version);
            // A tree changes every page that shows it, not only the
            // entry's own. The trees go before any page: a request between
            // a page purge and the tree drop would render the purged page
            // again with the old tree and store it past the tree's TTL.
            // An entry that cannot be read (a hard delete) may have been in a
            // tree; a spurious rebuild costs one query, a kept tree names the
            // deleted entry until it expires.
            let tree_changed = match post_id_of(event) {
                Some(id) => posts.get(id).await.map_or(true, |p| {
                    purges_singles(p.post_type.is_hierarchical(), event)
                }),
                None => false,
            };
            if tree_changed {
                queries.forget_trees();
            }
            let purged = cache.apply_domain_event(event, &namespace);
            if !purged.is_empty() {
                tracing::debug!("render cache purged {} key groups", purged.len());
            }
            // The pages linking to the entry as a neighbour or a related
            // entry show its title and address; when they cannot be named,
            // every entry page goes. In the render cache this and the tree
            // purge below are redundant today: `apply_domain_event` above
            // already drops every single page on a post event. They stay for
            // the day that sweep narrows; `forget_trees` is the one call here
            // that still does work of its own.
            match linked {
                Some(rows) => {
                    for row in rows {
                        cache
                            .invalidate_entry(&namespace, row.path.as_deref().unwrap_or(&row.slug));
                    }
                }
                None => {
                    cache.invalidate_entries(&namespace);
                }
            }
            if tree_changed {
                cache.invalidate_entries(&namespace);
            }
        }
        _ => cache.invalidate_theme(),
    }
}

/// Tells the CDN which URLs the event changed.
///
/// URLs, not cache keys: the edge knows nothing about theme namespaces.
/// A post event purges the entry itself plus the listings that show it,
/// because an edit changes a card's title and excerpt as surely as it
/// changes the page.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn purge_edge(
    purger: &Arc<dyn Purger>,
    posts: &vyasa_core::post::PostService,
    themes: &vyasa_db::repo::themes::ThemesRepo,
    theme_bundle: &crate::public::routes::BundleCache,
    plugin_surface: &crate::plugin_surface::PluginSurface,
    docs_bundles_enabled: bool,
    cards: &crate::social_card::SocialCards,
    event: &events::Event,
    base_url: Option<&str>,
    pattern: &vyasa_core::options::PermalinkPattern,
    linked: &[vyasa_db::content_models::PostRow],
) {
    let inputs = [(event, linked.to_vec())];
    purge_edge_batch(
        purger,
        posts,
        themes,
        theme_bundle,
        plugin_surface,
        docs_bundles_enabled,
        cards,
        &inputs,
        base_url,
        pattern,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn purge_edge_batch(
    purger: &Arc<dyn Purger>,
    posts: &vyasa_core::post::PostService,
    themes: &vyasa_db::repo::themes::ThemesRepo,
    theme_bundle: &crate::public::routes::BundleCache,
    plugin_surface: &crate::plugin_surface::PluginSurface,
    docs_bundles_enabled: bool,
    cards: &crate::social_card::SocialCards,
    batch: &[(&events::Event, Vec<vyasa_db::content_models::PostRow>)],
    base_url: Option<&str>,
    pattern: &vyasa_core::options::PermalinkPattern,
) {
    purge_edge_batch_with_discovery(purger, posts, cards, batch, base_url, pattern, || {
        discover_listing_pages(
            posts,
            themes,
            theme_bundle,
            plugin_surface,
            docs_bundles_enabled,
        )
    })
    .await;
}

fn is_card_withdrawal(event: &events::Event, post: &vyasa_db::content_models::PostRow) -> bool {
    matches!(event, events::Event::Trashed(_) | events::Event::Deleted(_))
        || matches!(
            event,
            events::Event::Updated(_) if post.status != vyasa_db::content_models::PostStatus::Published
        )
}

fn dedup_paths(paths: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::with_capacity(paths.len());
    paths.retain(|p| seen.insert(p.clone()));
}

async fn purge_withdrawal_cards(
    purger: &Arc<dyn Purger>,
    cards: &crate::social_card::SocialCards,
    base_url: Option<&str>,
    card_urls: Vec<crate::social_card::ServedUrl>,
) {
    let mut card_paths: Vec<String> = card_urls.iter().map(|url| url.path.clone()).collect();
    dedup_paths(&mut card_paths);
    if card_paths.is_empty() {
        return;
    }
    let ok = match edge_urls(base_url, &card_paths) {
        Some(urls) => purger.purge(urls).await,
        None => purger.purge_all().await,
    };
    if ok {
        cards.forget_urls(&card_urls);
    }
}

async fn purge_edge_batch_with_discovery<F, Fut>(
    purger: &Arc<dyn Purger>,
    posts: &vyasa_core::post::PostService,
    cards: &crate::social_card::SocialCards,
    batch: &[(&events::Event, Vec<vyasa_db::content_models::PostRow>)],
    base_url: Option<&str>,
    pattern: &vyasa_core::options::PermalinkPattern,
    discover: F,
) where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<ListingDiscovery, vyasa_common::AppError>>,
{
    struct ResolvedEvent<'a> {
        event: &'a events::Event,
        post: vyasa_db::content_models::PostRow,
        linked: &'a [vyasa_db::content_models::PostRow],
    }

    let mut resolved = Vec::with_capacity(batch.len());
    let mut sent_immediate_zone_purge = false;
    let mut immediate_zone_purged = false;
    let mut missing_post_ids = Vec::new();
    let mut any_include_listings = false;

    for (event, linked) in batch {
        let post_id = match event {
            events::Event::Published(e) => e.post_id,
            events::Event::Updated(e) => e.post_id,
            events::Event::Trashed(e) => e.post_id,
            events::Event::Restored(e) => e.post_id,
            events::Event::Deleted(e) => e.post_id,
            events::Event::CommentAdded(e) | events::Event::CommentApproved(e) => e.post_id,
            // An option or menu change can alter every page, and there is no
            // targeted list of which; purge the zone right away on its own.
            events::Event::OptionChanged(_) | events::Event::MenuChanged => {
                if !sent_immediate_zone_purge {
                    sent_immediate_zone_purge = true;
                    immediate_zone_purged = purger.purge_all().await;
                }
                continue;
            }
        };
        let Ok(post) = posts.get(post_id).await else {
            // The row is gone (a hard delete), so its URL cannot be derived.
            // Purge the zone immediately rather than waiting behind listing
            // discovery or unrelated targeted chunks.
            missing_post_ids.push(post_id);
            if !sent_immediate_zone_purge {
                sent_immediate_zone_purge = true;
                immediate_zone_purged = purger.purge_all().await;
            }
            continue;
        };
        if affects_public_listing(posts, event, &post).await {
            any_include_listings = true;
        }
        resolved.push(ResolvedEvent {
            event,
            post,
            linked,
        });
    }
    if immediate_zone_purged {
        for id in missing_post_ids {
            cards.forget_id(id);
        }
    }

    // Coalesce listing discovery to at most once per burst (for example a parent
    // rename emitting N child update events), rather than running per event.
    let (listing_pages, discovery_zone_fallback) = if any_include_listings {
        match discover().await {
            Ok(ListingDiscovery::Entries(pages)) => (pages, false),
            Ok(ListingDiscovery::ZoneFallback(pages)) => (pages, true),
            Err(err) => {
                // Keep evicting the entry, front page, feeds and cards via a
                // targeted purge too; a zone purge failure must not strand them.
                tracing::warn!(
                    "listing page discovery failed; supplementing targeted edge purge with purge_all: {err}"
                );
                (Vec::new(), true)
            }
        }
    } else {
        (Vec::new(), false)
    };

    let listing_overflow = any_include_listings && listing_pages.len() > MAX_TARGETED_LISTING_URLS;
    let effective_zone_fallback = discovery_zone_fallback || listing_overflow;

    let mut withdrawal_card_urls = Vec::new();
    let mut ordinary_card_urls = Vec::new();
    let mut paths = Vec::new();
    for item in &resolved {
        let is_post_event = post_id_of(item.event).is_some();
        paths.extend([
            pattern.path_for(&item.post),
            "/".to_owned(),
            "/feed.xml".to_owned(),
            "/atom.xml".to_owned(),
        ]);
        paths.extend(prior_public_url_path(item.event, &item.post, pattern));
        paths.extend(item.linked.iter().map(|row| pattern.path_for(row)));
        if is_post_event {
            let card_urls = cards.peek_urls(item.post.id, item.post.post_type);
            if is_card_withdrawal(item.event, &item.post) {
                withdrawal_card_urls.extend(card_urls);
            } else {
                paths.extend(card_urls.iter().map(|url| url.path.clone()));
                ordinary_card_urls.extend(card_urls);
            }
        }
    }
    if any_include_listings && !listing_overflow {
        paths.extend(
            listing_pages
                .iter()
                .map(|page| pattern.path_for_candidate(page)),
        );
    }

    // Purge withdrawn social card URLs in their own call before unrelated
    // batch chunks, and keep their tracking until that purge succeeds.
    purge_withdrawal_cards(purger, cards, base_url, withdrawal_card_urls).await;
    if send_edge_purge(purger, base_url, paths, effective_zone_fallback).await {
        cards.forget_urls(&ordinary_card_urls);
    }
}

async fn send_edge_purge(
    purger: &Arc<dyn Purger>,
    base_url: Option<&str>,
    mut paths: Vec<String>,
    effective_zone_fallback: bool,
) -> bool {
    dedup_paths(&mut paths);

    if paths.is_empty() {
        return if effective_zone_fallback {
            purger.purge_all().await
        } else {
            true
        };
    }
    match edge_urls(base_url, &paths) {
        Some(urls) => {
            let targeted_ok = purger.purge(urls).await;
            if effective_zone_fallback {
                let zone_ok = purger.purge_all().await;
                targeted_ok && zone_ok
            } else {
                targeted_ok
            }
        }
        None => purger.purge_all().await,
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn purge_entry_edge(
    purger: &Arc<dyn Purger>,
    cards: &crate::social_card::SocialCards,
    event: &events::Event,
    post: &vyasa_db::content_models::PostRow,
    base_url: Option<&str>,
    pattern: &vyasa_core::options::PermalinkPattern,
    linked: &[vyasa_db::content_models::PostRow],
    include_listings: bool,
    listing_pages: &[vyasa_db::content_models::ListingCandidateRow],
    zone_fallback: bool,
) {
    let is_post_event = post_id_of(event).is_some();
    let listing_overflow = include_listings && listing_pages.len() > MAX_TARGETED_LISTING_URLS;
    let effective_zone_fallback = zone_fallback || listing_overflow;
    let mut paths: Vec<String> = [
        pattern.path_for(post),
        "/".to_owned(),
        "/feed.xml".to_owned(),
        "/atom.xml".to_owned(),
    ]
    .into_iter()
    .chain(prior_public_url_path(event, post, pattern))
    .chain(linked.iter().map(|row| pattern.path_for(row)))
    .chain(
        listing_pages
            .iter()
            .filter(|_| include_listings && !listing_overflow)
            .map(|page| pattern.path_for_candidate(page)),
    )
    .collect();
    let mut ordinary_card_urls = Vec::new();
    let mut withdrawal_card_urls = Vec::new();
    if is_post_event {
        let card_urls = cards.peek_urls(post.id, post.post_type);
        if is_card_withdrawal(event, post) {
            withdrawal_card_urls = card_urls;
        } else {
            paths.extend(card_urls.iter().map(|url| url.path.clone()));
            ordinary_card_urls = card_urls;
        }
    }
    purge_withdrawal_cards(purger, cards, base_url, withdrawal_card_urls).await;
    if send_edge_purge(purger, base_url, paths, effective_zone_fallback).await {
        cards.forget_urls(&ordinary_card_urls);
    }
}

/// Upper bound on targeted listing URLs appended to a single edge purge.
///
/// When a site has more matching listing pages than this (for example a theme
/// `single` template with a "latest posts" sidebar across thousands of posts,
/// or a custom docs type whose layout embeds a `collection` block), sending
/// every URL in small CDN batches hits rate limits and backs up the invalidator
/// task. Past this threshold, the invalidator drops the listing URL list and
/// falls back to `purge_all`, keeping only the small base entry/feed purge.
const MAX_TARGETED_LISTING_URLS: usize = 250;

/// Outcome of listing-block discovery for an edge purge.
enum ListingDiscovery {
    /// Every public URL rendering a listing block was enumerated as a targeted
    /// entry candidate.
    Entries(Vec<vyasa_db::content_models::ListingCandidateRow>),
    /// In addition to the enumerated entry URLs, unenumerable public routes
    /// (for example composing/collection `archive` or `search` templates, or
    /// mounted docs bundles under a listing `page` template) render listing
    /// blocks, so supplement targeted URL purges with `purge_all`.
    ZoneFallback(Vec<vyasa_db::content_models::ListingCandidateRow>),
}

/// Active theme's parsed layout, preferring the in-memory bundle cache before
/// reading the theme row from the database.
async fn active_theme_layout(
    themes: &vyasa_db::repo::themes::ThemesRepo,
    theme_bundle: &crate::public::routes::BundleCache,
) -> Result<Option<vyasa_themes::Layout>, vyasa_common::AppError> {
    let Some((name, version)) = themes.active_identity().await? else {
        return Ok(None);
    };
    let namespace = crate::render_cache::theme_namespace(&name, version);
    if let Some(bundle) = theme_bundle.get(&namespace) {
        return Ok(Some(bundle.layout.clone()));
    }
    let Some(active) = themes.get_active().await? else {
        return Ok(None);
    };
    let layout: vyasa_themes::Layout = serde_json::from_value(active.layout).map_err(|err| {
        vyasa_common::AppError::internal_msg(format!("theme layout parse: {err}"))
    })?;
    Ok(Some(layout))
}

/// Whether a theme template slot (`index`, `single`, `page`, `archive`,
/// `search`, `not-found`) resolves any listing block (`latest-posts` or
/// `collection`) via the renderer's own [`vyasa_themes::template_sections_iter`].
fn template_has_listing_block(
    layout: &vyasa_themes::Layout,
    template: vyasa_themes::TemplateType,
) -> bool {
    vyasa_themes::template_sections_iter(layout, template)
        .any(|s| matches!(s.kind.as_str(), "latest-posts" | "collection"))
}

/// Discovers published, unprotected entries whose resolved section set — both
/// the active theme's `page`/`single` template regions and the entry's own or
/// type-level body tree via [`crate::public::routes::resolved_sections_for_entry`]
/// — contains a listing block (`latest-posts` or `collection`), and flags when
/// unenumerable non-entry routes (`archive`, `search`, or mounted docs bundles
/// under a listing `page` template) also resolve a listing block.
async fn discover_listing_pages(
    posts: &vyasa_core::post::PostService,
    themes: &vyasa_db::repo::themes::ThemesRepo,
    theme_bundle: &crate::public::routes::BundleCache,
    plugin_surface: &crate::plugin_surface::PluginSurface,
    docs_bundles_enabled: bool,
) -> Result<ListingDiscovery, vyasa_common::AppError> {
    use vyasa_themes::TemplateType;

    let theme_layout = active_theme_layout(themes, theme_bundle).await?;
    let page_template_has_listing = theme_layout
        .as_ref()
        .is_some_and(|l| template_has_listing_block(l, TemplateType::Page));
    let single_template_has_listing = theme_layout
        .as_ref()
        .is_some_and(|l| template_has_listing_block(l, TemplateType::Single));
    // Any listing block (`latest-posts` or `collection`, flat or composing) in
    // `archive` or `search` is resolved into `regions` by `resolve_sections`
    // and can be printed on dynamic taxonomy/date/author/search routes, so
    // treat it as zone-fallback input. Same for mounted docs bundles when the
    // `page` template resolves a listing block.
    let non_entry_needs_zone_purge = theme_layout.as_ref().is_some_and(|l| {
        template_has_listing_block(l, TemplateType::Archive)
            || template_has_listing_block(l, TemplateType::Search)
    }) || (docs_bundles_enabled && page_template_has_listing);

    let mut candidate_types = std::collections::BTreeSet::new();
    if let Some(layout) = &theme_layout {
        for slug in layout.types.keys() {
            if !matches!(slug.as_str(), "post" | "page" | "block") {
                candidate_types.insert(slug.clone());
            }
        }
    }
    for slug in plugin_surface.type_layout_slugs().await {
        if !matches!(slug.as_str(), "post" | "page" | "block") {
            candidate_types.insert(slug);
        }
    }

    // Enumerate entries whose template (`page` / `single`) or custom type
    // layout (`types.<slug>` winning over plugin type layout, skipping
    // built-in keys `post`, `page`, `block` that the renderer ignores)
    // resolves a listing block. Because `resolve_sections` always resolves
    // `layout.page`/`layout.single` into `regions` even when an entry has its
    // own body layout, a listing block in `page` or `single` includes every
    // published entry rendered through that template.
    let mut inherited_listing_types = Vec::new();
    if page_template_has_listing {
        inherited_listing_types.push("page".to_owned());
    }
    for slug in candidate_types {
        let effective_type_tree =
            if let Some(tree) = theme_layout.as_ref().and_then(|l| l.type_sections(&slug)) {
                Some(tree.to_vec())
            } else {
                plugin_surface
                    .type_layout(&slug)
                    .await
                    .filter(|tree| !tree.is_empty())
            };
        if let Some(tree) = effective_type_tree {
            if sections_have_listing_block(&tree) {
                inherited_listing_types.push(slug);
            }
        }
    }

    let fetch = |after_id| {
        posts.published_listing_candidates(
            &inherited_listing_types,
            single_template_has_listing,
            after_id,
            LISTING_CANDIDATE_BATCH,
        )
    };
    let Some(matched) = collect_listing_entries(
        fetch,
        theme_layout.as_ref(),
        plugin_surface,
        MAX_TARGETED_LISTING_URLS,
    )
    .await?
    else {
        tracing::debug!(
            "listing page discovery exceeded {MAX_TARGETED_LISTING_URLS} URLs; falling back to purge_all"
        );
        return Ok(ListingDiscovery::ZoneFallback(Vec::new()));
    };
    if non_entry_needs_zone_purge {
        Ok(ListingDiscovery::ZoneFallback(matched))
    } else {
        Ok(ListingDiscovery::Entries(matched))
    }
}

/// Candidate rows read per query during listing discovery.
const LISTING_CANDIDATE_BATCH: i64 = 500;

/// Reads candidates from `fetch` (the rows after an id, in id order) until
/// they run out, keeping those [`filter_listing_entries`] matches.
///
/// Returns `None` once more than `limit` match, without reading further.
async fn collect_listing_entries<F, Fut>(
    mut fetch: F,
    theme_layout: Option<&vyasa_themes::Layout>,
    plugin_surface: &crate::plugin_surface::PluginSurface,
    limit: usize,
) -> Result<Option<Vec<vyasa_db::content_models::ListingCandidateRow>>, vyasa_common::error::AppError>
where
    F: FnMut(i64) -> Fut,
    Fut: std::future::Future<
        Output = Result<
            Vec<vyasa_db::content_models::ListingCandidateRow>,
            vyasa_common::error::AppError,
        >,
    >,
{
    let mut matched = Vec::new();
    let mut after_id = 0;
    loop {
        let batch = fetch(after_id).await?;
        let Some(last) = batch.last() else {
            return Ok(Some(matched));
        };
        after_id = last.id;
        let room = limit - matched.len();
        let Some(more) = filter_listing_entries(batch, theme_layout, plugin_surface, room).await
        else {
            return Ok(None);
        };
        matched.extend(more);
    }
}

/// Filters candidate entries to those whose resolved section tree (via the
/// renderer's [`crate::public::routes::resolved_sections_for_entry`]) contains
/// a listing block.
///
/// Returns `None` as soon as the number of matching listing entries exceeds
/// `limit`, so callers can cut over to `purge_all` instead of sending an
/// unbounded URL list to the CDN.
async fn filter_listing_entries(
    candidates: Vec<vyasa_db::content_models::ListingCandidateRow>,
    theme_layout: Option<&vyasa_themes::Layout>,
    plugin_surface: &crate::plugin_surface::PluginSurface,
    limit: usize,
) -> Option<Vec<vyasa_db::content_models::ListingCandidateRow>> {
    let mut matched = Vec::new();
    for entry in candidates {
        let sections = crate::public::routes::resolved_sections_for_entry(
            theme_layout,
            plugin_surface,
            entry.post_type,
            entry.layout.as_ref(),
        )
        .await;
        if sections_have_listing_block(&sections) {
            if matched.len() >= limit {
                return None;
            }
            matched.push(entry);
        }
    }
    Some(matched)
}

/// Whether `event` on `post` can affect public composed listing pages.
///
/// - Publication announcements are only trusted when the loaded row is
///   `published` now (a plugin with `events:emit` cannot force listing
///   discovery for a draft by announcing `PostPublished`).
/// - Updates, trashes, restores and deletes discover listings when the entry
///   is `published` now, was verified `published` immediately before the
///   mutation, or has published descendants (so renaming or retitling a
///   non-public parent still refreshes descendants' listings while creating
///   a standalone hierarchical draft does not).
/// - Comment and non-post events never discover listing pages.
fn affects_public_listing_row(
    event: &events::Event,
    post: &vyasa_db::content_models::PostRow,
    has_published_descendants: bool,
) -> bool {
    let is_published = post.status == vyasa_db::content_models::PostStatus::Published;
    match event {
        events::Event::Published(_) => is_published,
        events::Event::Updated(e) => {
            e.listing_changed
                && (is_published
                    || e.was_public
                    || (post.post_type.is_hierarchical() && has_published_descendants))
        }
        events::Event::Trashed(e) => {
            is_published
                || e.was_public
                || (post.post_type.is_hierarchical() && has_published_descendants)
        }
        events::Event::Restored(_) | events::Event::Deleted(_) => {
            is_published || (post.post_type.is_hierarchical() && has_published_descendants)
        }
        events::Event::CommentAdded(_)
        | events::Event::CommentApproved(_)
        | events::Event::OptionChanged(_)
        | events::Event::MenuChanged => false,
    }
}

async fn affects_public_listing(
    posts: &vyasa_core::post::PostService,
    event: &events::Event,
    post: &vyasa_db::content_models::PostRow,
) -> bool {
    if affects_public_listing_row(event, post, false) {
        return true;
    }
    if matches!(event, events::Event::Updated(e) if !e.listing_changed) {
        return false;
    }
    if !post.post_type.is_hierarchical()
        || !matches!(
            event,
            events::Event::Updated(_)
                | events::Event::Trashed(_)
                | events::Event::Restored(_)
                | events::Event::Deleted(_)
        )
    {
        return false;
    }
    match posts.has_published_descendants(post.id).await {
        Ok(has) => has,
        Err(err) => {
            tracing::warn!(
                "published descendants check failed for post {}; purging listings: {err}",
                post.id
            );
            true
        }
    }
}

/// Resolves the previous public URL path carried on an `Updated` or `Trashed`
/// event, if any, so a withdrawal processed after a later rename still purges
/// the address that served the entry.
fn prior_public_url_path(
    event: &events::Event,
    post: &vyasa_db::content_models::PostRow,
    pattern: &vyasa_core::options::PermalinkPattern,
) -> Option<String> {
    let prior = match event {
        events::Event::Updated(e) => e.prior_public_path.as_deref(),
        events::Event::Trashed(e) => e.prior_public_path.as_deref(),
        _ => None,
    }?;
    if prior.is_empty() {
        return None;
    }
    if prior.starts_with('/') {
        return Some(prior.to_owned());
    }
    let mut prev_row = post.clone();
    prior.clone_into(&mut prev_row.slug);
    prev_row.path = Some(prior.to_owned());
    Some(pattern.path_for(&prev_row))
}

/// Whether a resolved section tree contains a listing block (`latest-posts` or
/// `collection`), including nested descendants inside container sections.
fn sections_have_listing_block(sections: &[vyasa_themes::Section]) -> bool {
    sections
        .iter()
        .flat_map(vyasa_themes::Section::walk)
        .any(|s| matches!(s.kind.as_str(), "latest-posts" | "collection"))
}

/// Whether a stored page layout JSON contains a listing block (`latest-posts`
/// or `collection`).
#[cfg(test)]
fn has_listing_block(layout: Option<&serde_json::Value>) -> bool {
    sections_have_listing_block(&vyasa_themes::page_sections(layout))
}

/// The absolute URLs to purge, or `None` when they cannot be formed.
fn edge_urls(base_url: Option<&str>, paths: &[String]) -> Option<Vec<String>> {
    let base = base_url.map(str::trim).filter(|b| !b.is_empty())?;
    let base = base.trim_end_matches('/');
    Some(paths.iter().map(|p| format!("{base}{p}")).collect())
}

#[cfg(test)]
mod edge_url_tests {
    use super::edge_urls;

    #[test]
    fn purge_urls_are_absolute_or_nothing() {
        let paths = vec!["/post/hello".to_owned(), "/".to_owned()];
        // The shape the CDN accepts. These were sent as bare paths and
        // refused, silently, for as long as edge caching had existed.
        assert_eq!(
            edge_urls(Some("https://example.test/"), &paths).unwrap(),
            ["https://example.test/post/hello", "https://example.test/"]
        );
        // No address configured: there is nothing to make them absolute
        // with, and the caller purges everything instead.
        assert!(edge_urls(None, &paths).is_none());
        assert!(edge_urls(Some("  "), &paths).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Purger` that records what it was asked to drop.
    #[derive(Default)]
    struct Recording {
        urls: std::sync::Mutex<Vec<String>>,
        all: std::sync::atomic::AtomicBool,
    }

    impl Purger for Recording {
        fn purge<'a>(
            &'a self,
            urls: Vec<String>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            self.urls.lock().unwrap().extend(urls);
            Box::pin(async { true })
        }

        fn purge_all<'a>(
            &'a self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            self.all.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { true })
        }
    }

    fn row(id: i64) -> vyasa_db::content_models::PostRow {
        let now = chrono::Utc::now();
        vyasa_db::content_models::PostRow {
            id,
            sticky: false,
            lang: String::new(),
            translation_group: None,
            post_type: vyasa_db::content_models::PostType::Post,
            status: vyasa_db::content_models::PostStatus::Published,
            slug: "hello".to_owned(),
            title: "Hello".to_owned(),
            content: serde_json::json!([]),
            layout: None,
            excerpt: None,
            author_id: 1,
            parent_id: None,
            meta: serde_json::json!({}),
            published_at: Some(now),
            scheduled_for: None,
            password_hash: None,
            created_at: now,
            updated_at: now,
            path: None,
            position: 0,
        }
    }

    /// Runs `purge_entry_edge` for `event` on entry 7, which has a served
    /// card; returns the purged URLs and the cards it leaves.
    async fn edge_purge_of(
        event: &events::Event,
    ) -> (Vec<String>, crate::social_card::SocialCards) {
        let recording = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = recording.clone();
        let cards = crate::social_card::SocialCards::new(1 << 20);
        cards.record_served_for_test(7, "post", "0123456789abcdef");
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        let post = row(7);
        purge_entry_edge(
            &purger,
            &cards,
            event,
            &post,
            Some("https://site/"),
            &pattern,
            &[],
            affects_public_listing_row(event, &post, false),
            &[],
            false,
        )
        .await;
        assert!(!recording.all.load(std::sync::atomic::Ordering::SeqCst));
        let urls = recording.urls.lock().unwrap().clone();
        (urls, cards)
    }

    #[tokio::test]
    async fn an_entry_change_purges_its_card_url_at_the_edge() {
        let (urls, cards) = edge_purge_of(&events::Event::Updated(events::PostUpdated {
            post_id: 7,
            was_public: true,
            prior_public_path: None,
            listing_changed: true,
        }))
        .await;
        assert!(
            urls.contains(&"https://site/_card/7-0123456789abcdef.png".to_owned()),
            "{urls:?}"
        );
        assert!(cards
            .take_urls(7, vyasa_db::content_models::PostType::Post)
            .is_empty());
    }

    #[tokio::test]
    async fn a_comment_leaves_the_card_alone() {
        let comment = events::Event::CommentAdded(events::CommentAdded {
            comment_id: 1,
            post_id: 7,
        });
        let (urls, cards) = edge_purge_of(&comment).await;
        assert!(!urls.iter().any(|u| u.contains("/_card/")), "{urls:?}");
        assert_eq!(
            cards
                .take_urls(7, vyasa_db::content_models::PostType::Post)
                .len(),
            1
        );
    }

    fn published(id: i64) -> events::Event {
        events::Event::Published(events::PostPublished {
            post_id: id,
            author_id: 1,
        })
    }

    #[test]
    fn publishing_a_doc_refreshes_other_docs_pages() {
        assert!(purges_singles(true, &published(1)));
        assert!(purges_singles(
            true,
            &events::Event::Updated(events::PostUpdated {
                post_id: 1,
                was_public: true,
                prior_public_path: None,
                listing_changed: true,
            })
        ));
        assert!(purges_singles(
            true,
            &events::Event::Trashed(events::PostTrashed {
                post_id: 1,
                was_public: true,
                prior_public_path: None,
            })
        ));
    }

    #[test]
    fn publishing_a_post_needs_no_tree_refresh() {
        // The render cache drops every single on a publish already
        // (`CacheService::apply_domain_event`: a page can list entries);
        // the tree sweep and `forget_trees` are for hierarchical types only.
        assert!(!purges_singles(false, &published(1)));
    }

    fn test_post_row(
        id: i64,
        post_type: vyasa_db::content_models::PostType,
        status: vyasa_db::content_models::PostStatus,
        slug: &str,
        layout: Option<serde_json::Value>,
    ) -> vyasa_db::repo::NewPost {
        vyasa_db::repo::NewPost {
            id,
            post_type,
            status,
            slug: slug.to_owned(),
            title: slug.to_owned(),
            content: serde_json::json!({"schema_version": 1, "blocks": []}),
            excerpt: None,
            author_id: 1,
            parent_id: None,
            meta: serde_json::json!({}),
            published_at: Some(chrono::Utc::now()),
            scheduled_for: None,
            password_hash: None,
            layout,
            position: 0,
            path_prefix: None,
        }
    }

    async fn seed_listing_fixture(db: &vyasa_testkit::TestDb) -> vyasa_core::post::PostService {
        use vyasa_db::content_models::{PostStatus, PostType};

        vyasa_db::repo::UsersRepo::new(db.pool().clone())
            .insert(&vyasa_db::repo::NewUser {
                id: 1,
                email: "edge-purge@example.com",
                username: "edgepurge",
                display_name: "EdgePurge",
                password_hash: Some("hash"),
                role: vyasa_db::models::Role::Admin,
                bio: "",
            })
            .await
            .expect("seed user");
        let repo = vyasa_db::repo::PostsRepo::new(db.pool().clone());
        let entries = [
            test_post_row(
                10,
                PostType::Post,
                PostStatus::Published,
                "fresh-post",
                None,
            ),
            test_post_row(
                20,
                PostType::Page,
                PostStatus::Published,
                "blog",
                Some(serde_json::json!([{"id": "list", "kind": "latest-posts"}])),
            ),
            test_post_row(
                21,
                PostType::Page,
                PostStatus::Published,
                "library",
                Some(serde_json::json!([{
                    "id": "band",
                    "kind": "band",
                    "children": [{
                        "id": "grid",
                        "kind": "collection",
                        "settings": {"bind": {"source": "post"}}
                    }]
                }])),
            ),
            test_post_row(
                22,
                PostType::Page,
                PostStatus::Published,
                "about",
                Some(serde_json::json!([{"id": "hero", "kind": "hero"}])),
            ),
            test_post_row(23, PostType::Page, PostStatus::Published, "contact", None),
            test_post_row(
                24,
                PostType::Page,
                PostStatus::Draft,
                "draft-blog",
                Some(serde_json::json!([{"id": "list", "kind": "latest-posts"}])),
            ),
        ];
        for entry in &entries {
            repo.insert(entry).await.expect("insert entry");
        }
        vyasa_core::post::PostService::new(repo)
    }

    #[tokio::test]
    async fn a_post_event_purges_pages_with_listing_blocks_and_skips_others() {
        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );

        let themes = vyasa_db::repo::themes::ThemesRepo::new(db.pool().clone());
        let theme_bundle = crate::public::routes::BundleCache::default();
        let plugin_surface = crate::plugin_surface::PluginSurface::new();

        for event in [
            published(10),
            events::Event::Updated(events::PostUpdated {
                post_id: 10,
                was_public: true,
                prior_public_path: None,
                listing_changed: true,
            }),
            events::Event::Trashed(events::PostTrashed {
                post_id: 10,
                was_public: true,
                prior_public_path: None,
            }),
            events::Event::Restored(events::PostRestored { post_id: 10 }),
        ] {
            let recording = Arc::new(Recording::default());
            let purger: Arc<dyn Purger> = recording.clone();
            let cards = crate::social_card::SocialCards::new(1 << 20);
            purge_edge(
                &purger,
                &posts,
                &themes,
                &theme_bundle,
                &plugin_surface,
                false,
                &cards,
                &event,
                Some("https://site/"),
                &pattern,
                &[],
            )
            .await;
            assert!(
                !recording.all.load(std::sync::atomic::Ordering::SeqCst),
                "{event:?} should use targeted purge"
            );
            let urls = recording.urls.lock().unwrap().clone();
            assert!(
                urls.contains(&"https://site/blog".to_owned()),
                "{event:?} must purge latest-posts page: {urls:?}"
            );
            assert!(
                urls.contains(&"https://site/library".to_owned()),
                "{event:?} must purge collection page: {urls:?}"
            );
            assert!(
                !urls.contains(&"https://site/about".to_owned()),
                "{event:?} must not purge non-listing page: {urls:?}"
            );
            assert!(
                !urls.contains(&"https://site/contact".to_owned()),
                "{event:?} must not purge plain page: {urls:?}"
            );
            assert!(
                !urls.contains(&"https://site/draft-blog".to_owned()),
                "{event:?} must not purge draft listing page: {urls:?}"
            );
        }

        let recording = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = recording.clone();
        let cards = crate::social_card::SocialCards::new(1 << 20);
        purge_edge(
            &purger,
            &posts,
            &themes,
            &theme_bundle,
            &plugin_surface,
            false,
            &cards,
            &events::Event::CommentAdded(events::CommentAdded {
                comment_id: 1,
                post_id: 10,
            }),
            Some("https://site/"),
            &pattern,
            &[],
        )
        .await;
        let urls = recording.urls.lock().unwrap().clone();
        assert!(
            !urls.contains(&"https://site/blog".to_owned())
                && !urls.contains(&"https://site/library".to_owned()),
            "comments must not purge listing pages: {urls:?}"
        );
    }

    #[test]
    fn has_listing_block_detects_direct_and_nested_listings() {
        assert!(!has_listing_block(None));
        assert!(!has_listing_block(Some(&serde_json::json!([]))));
        assert!(!has_listing_block(Some(&serde_json::json!([
            {"id": "hero", "kind": "hero"}
        ]))));
        assert!(has_listing_block(Some(&serde_json::json!([
            {"id": "list", "kind": "latest-posts"}
        ]))));
        assert!(has_listing_block(Some(&serde_json::json!([
            {
                "id": "wrap",
                "kind": "columns",
                "children": [{"id": "col", "kind": "collection"}]
            }
        ]))));
    }

    #[tokio::test]
    async fn purge_entry_edge_adds_listing_pages_once_and_ignores_others() {
        let recording = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = recording.clone();
        let cards = crate::social_card::SocialCards::new(1 << 20);
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        let mut blog = row(20);
        blog.post_type = vyasa_db::content_models::PostType::Page;
        blog.slug = "blog".to_owned();
        blog.layout = Some(serde_json::json!([
            {"id": "list", "kind": "latest-posts"},
            {"id": "col", "kind": "collection"}
        ]));
        let mut collection_page = row(21);
        collection_page.post_type = vyasa_db::content_models::PostType::Page;
        collection_page.slug = "catalog".to_owned();
        collection_page.layout = Some(serde_json::json!([{
            "id": "band",
            "kind": "band",
            "children": [{"id": "col", "kind": "collection"}]
        }]));
        let mut static_page = row(22);
        static_page.post_type = vyasa_db::content_models::PostType::Page;
        static_page.slug = "about".to_owned();
        static_page.layout = Some(serde_json::json!([{"id": "hero", "kind": "hero"}]));

        let candidate_of =
            |r: &vyasa_db::content_models::PostRow| vyasa_db::content_models::ListingCandidateRow {
                id: r.id,
                post_type: r.post_type,
                slug: r.slug.clone(),
                parent_id: r.parent_id,
                path: r.path.clone(),
                layout: r.layout.clone(),
                published_at: r.published_at,
                created_at: r.created_at,
            };

        let plugin_surface = crate::plugin_surface::PluginSurface::new();
        let filtered = filter_listing_entries(
            vec![
                candidate_of(&blog),
                candidate_of(&collection_page),
                candidate_of(&static_page),
            ],
            None,
            &plugin_surface,
            MAX_TARGETED_LISTING_URLS,
        )
        .await
        .expect("three candidates stay below the targeted listing limit");

        // Passing `blog` as both `post` and a composed page checks deduplication.
        purge_entry_edge(
            &purger,
            &cards,
            &published(20),
            &blog,
            Some("https://site/"),
            &pattern,
            &[],
            true,
            &filtered,
            false,
        )
        .await;

        let urls = recording.urls.lock().unwrap().clone();
        assert_eq!(
            urls.iter()
                .filter(|u| u.as_str() == "https://site/blog")
                .count(),
            1,
            "{urls:?}"
        );
        assert!(
            urls.contains(&"https://site/catalog".to_owned()),
            "{urls:?}"
        );
        assert!(!urls.contains(&"https://site/about".to_owned()), "{urls:?}");
    }

    #[tokio::test]
    async fn filter_listing_entries_cuts_over_past_max_targeted_listing_urls() {
        let now = chrono::Utc::now();
        let make_candidate =
            |id: i64, has_listing: bool| vyasa_db::content_models::ListingCandidateRow {
                id,
                post_type: vyasa_db::content_models::PostType::Page,
                slug: format!("p-{id}"),
                parent_id: None,
                path: None,
                layout: Some(if has_listing {
                    serde_json::json!([{"id": "list", "kind": "latest-posts"}])
                } else {
                    serde_json::json!([{"id": "hero", "kind": "hero"}])
                }),
                published_at: Some(now),
                created_at: now,
            };
        let plugin_surface = crate::plugin_surface::PluginSurface::new();

        // Non-listing candidates do not count toward the limit; exactly `limit`
        // listing matches stay targeted.
        let mut at_limit = vec![make_candidate(1, false), make_candidate(2, false)];
        let limit_i64 = i64::try_from(MAX_TARGETED_LISTING_URLS).unwrap();
        at_limit.extend((10..10 + limit_i64).map(|id| make_candidate(id, true)));
        let kept = filter_listing_entries(
            at_limit.clone(),
            None,
            &plugin_surface,
            MAX_TARGETED_LISTING_URLS,
        )
        .await
        .expect("at-limit listing entries stay targeted");
        assert_eq!(kept.len(), MAX_TARGETED_LISTING_URLS);

        // One more matching listing entry crosses the threshold and cuts over.
        at_limit.push(make_candidate(10_000, true));
        let overflow =
            filter_listing_entries(at_limit, None, &plugin_surface, MAX_TARGETED_LISTING_URLS)
                .await;
        assert!(
            overflow.is_none(),
            "matching entries past MAX_TARGETED_LISTING_URLS must signal zone fallback"
        );
    }

    #[tokio::test]
    async fn listing_discovery_reads_batches_until_the_url_limit() {
        let now = chrono::Utc::now();
        let page = |id: i64, kind: &str| vyasa_db::content_models::ListingCandidateRow {
            id,
            post_type: vyasa_db::content_models::PostType::Page,
            slug: format!("p-{id}"),
            parent_id: None,
            path: None,
            layout: Some(serde_json::json!([{"id": "s", "kind": kind}])),
            published_at: Some(now),
            created_at: now,
        };
        let surface = crate::plugin_surface::PluginSurface::new();
        let rows = [
            page(1, "hero"),
            page(2, "hero"),
            page(3, "latest-posts"),
            page(4, "latest-posts"),
            page(5, "latest-posts"),
            page(6, "hero"),
        ];
        let reads = std::cell::RefCell::new(Vec::new());
        let fetch = |after_id: i64| {
            reads.borrow_mut().push(after_id);
            let batch: Vec<_> = rows
                .iter()
                .filter(|row| row.id > after_id)
                .take(2)
                .cloned()
                .collect();
            async move { Ok(batch) }
        };

        let all = collect_listing_entries(fetch, None, &surface, 3)
            .await
            .expect("fetch")
            .expect("at the limit");
        let ids: Vec<i64> = all.iter().map(|row| row.id).collect();
        assert_eq!(ids, [3, 4, 5], "matches past the first batch are found");
        assert_eq!(*reads.borrow(), [0, 2, 4, 6]);

        reads.borrow_mut().clear();
        let over = collect_listing_entries(fetch, None, &surface, 1)
            .await
            .expect("fetch");
        assert!(over.is_none());
        assert_eq!(*reads.borrow(), [0, 2], "stops reading past the limit");
    }

    #[tokio::test]
    async fn purge_entry_edge_cuts_over_to_purge_all_past_listing_url_limit() {
        let now = chrono::Utc::now();
        let make_page = |id: i64| vyasa_db::content_models::ListingCandidateRow {
            id,
            post_type: vyasa_db::content_models::PostType::Page,
            slug: format!("listing-{id}"),
            parent_id: None,
            path: None,
            layout: Some(serde_json::json!([{"id": "list", "kind": "latest-posts"}])),
            published_at: Some(now),
            created_at: now,
        };
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        let cards = crate::social_card::SocialCards::new(1 << 20);

        // Exactly at the limit: targeted listing URLs are sent and purge_all is not.
        let limit_i64 = i64::try_from(MAX_TARGETED_LISTING_URLS).unwrap();
        let at_limit: Vec<_> = (1..=limit_i64).map(make_page).collect();
        let rec_ok = Arc::new(Recording::default());
        let purger_ok: Arc<dyn Purger> = rec_ok.clone();
        purge_entry_edge(
            &purger_ok,
            &cards,
            &published(7),
            &row(7),
            Some("https://site/"),
            &pattern,
            &[],
            true,
            &at_limit,
            false,
        )
        .await;
        assert!(
            !rec_ok.all.load(std::sync::atomic::Ordering::SeqCst),
            "at-limit listing purge must not trigger purge_all"
        );
        assert!(rec_ok
            .urls
            .lock()
            .unwrap()
            .contains(&"https://site/listing-1".to_owned()));

        // One past the limit: purge_all runs instead of sending the listing URL list.
        let mut over_limit = at_limit;
        over_limit.push(make_page(limit_i64 + 1));
        let rec_over = Arc::new(Recording::default());
        let purger_over: Arc<dyn Purger> = rec_over.clone();
        purge_entry_edge(
            &purger_over,
            &cards,
            &published(7),
            &row(7),
            Some("https://site/"),
            &pattern,
            &[],
            true,
            &over_limit,
            false,
        )
        .await;
        assert!(
            rec_over.all.load(std::sync::atomic::Ordering::SeqCst),
            "overflow past MAX_TARGETED_LISTING_URLS must trigger purge_all"
        );
        let sent = rec_over.urls.lock().unwrap().clone();
        assert!(
            !sent.iter().any(|u| u.starts_with("https://site/listing-")),
            "listing URL list must not be sent when cutting over to purge_all: {sent:?}"
        );
        assert!(
            sent.contains(&"https://site/post/hello".to_owned()),
            "base entry URL remains targeted alongside purge_all: {sent:?}"
        );
    }

    #[tokio::test]
    async fn discovery_failure_sends_targeted_urls_even_when_zone_purge_errors() {
        /// Simulates a CDN whose zone-wide `purge_all` call errors while
        /// single-URL `purge` calls succeed cleanly.
        #[derive(Default)]
        struct ZoneFailingPurger {
            urls: std::sync::Mutex<Vec<String>>,
            zone_attempts: std::sync::atomic::AtomicUsize,
        }

        impl Purger for ZoneFailingPurger {
            fn purge<'a>(
                &'a self,
                urls: Vec<String>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
            {
                self.urls.lock().unwrap().extend(urls);
                Box::pin(async { true })
            }

            fn purge_all<'a>(
                &'a self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
            {
                self.zone_attempts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tracing::warn!("simulated zone purge refusal (HTTP 500)");
                Box::pin(async { false })
            }
        }

        let purger_impl = Arc::new(ZoneFailingPurger::default());
        let purger: Arc<dyn Purger> = purger_impl.clone();
        let cards = crate::social_card::SocialCards::new(1 << 20);
        cards.record_served_for_test(7, "post", "0123456789abcdef");
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );

        purge_entry_edge(
            &purger,
            &cards,
            &events::Event::Updated(events::PostUpdated {
                post_id: 7,
                was_public: true,
                prior_public_path: None,
                listing_changed: true,
            }),
            &row(7),
            Some("https://site/"),
            &pattern,
            &[],
            true,
            &[],
            true,
        )
        .await;

        assert_eq!(
            purger_impl
                .zone_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "discovery failure must still attempt a supplemental zone purge"
        );
        let urls = purger_impl.urls.lock().unwrap().clone();
        for expected in [
            "https://site/post/hello",
            "https://site/",
            "https://site/feed.xml",
            "https://site/atom.xml",
            "https://site/_card/7-0123456789abcdef.png",
        ] {
            assert!(
                urls.contains(&expected.to_owned()),
                "missing targeted URL {expected} in {urls:?}"
            );
        }
    }

    async fn next_post_event(
        rx: &mut tokio::sync::broadcast::Receiver<events::Event>,
        target_post_id: i64,
    ) -> events::Event {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Ok(event) if post_id_of(&event) == Some(target_post_id) => return event,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(err) => panic!("event channel closed unexpectedly: {err}"),
                }
            }
        })
        .await
        .expect("timed out waiting for post event")
    }

    async fn run_purge_edge_with(
        db: &vyasa_testkit::TestDb,
        posts: &vyasa_core::post::PostService,
        plugin_surface: &crate::plugin_surface::PluginSurface,
        event: &events::Event,
        linked: &[vyasa_db::content_models::PostRow],
    ) -> (Vec<String>, bool) {
        let recording = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = recording.clone();
        let themes = vyasa_db::repo::themes::ThemesRepo::new(db.pool().clone());
        let theme_bundle = crate::public::routes::BundleCache::default();
        let cards = crate::social_card::SocialCards::new(1 << 20);
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        purge_edge(
            &purger,
            posts,
            &themes,
            &theme_bundle,
            plugin_surface,
            false,
            &cards,
            event,
            Some("https://site/"),
            &pattern,
            linked,
        )
        .await;
        let urls = recording.urls.lock().unwrap().clone();
        let purged_all = recording.all.load(std::sync::atomic::Ordering::SeqCst);
        (urls, purged_all)
    }

    async fn run_purge_edge(
        db: &vyasa_testkit::TestDb,
        posts: &vyasa_core::post::PostService,
        event: &events::Event,
        linked: &[vyasa_db::content_models::PostRow],
    ) -> (Vec<String>, bool) {
        let plugin_surface = crate::plugin_surface::PluginSurface::new();
        run_purge_edge_with(db, posts, &plugin_surface, event, linked).await
    }

    async fn create_test_post(
        posts: &vyasa_core::post::PostService,
        status: vyasa_db::content_models::PostStatus,
        slug: &str,
    ) -> vyasa_db::content_models::PostRow {
        use vyasa_core::block::{Block, BlockDocument, BlockKind};
        use vyasa_db::content_models::PostType;

        posts
            .create(vyasa_core::post::CreatePost {
                post_type: PostType::Post,
                status,
                title: slug.to_owned(),
                slug: Some(slug.to_owned()),
                content: BlockDocument::new(vec![Block::new(
                    BlockKind::Paragraph,
                    serde_json::json!({"text": slug}),
                )]),
                excerpt: None,
                author_id: 1,
                parent_id: None,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: None,
                position: None,
            })
            .await
            .expect("create post")
    }

    #[tokio::test]
    async fn draft_only_save_sends_no_listing_urls() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let linked_live = posts.get(10).await.expect("seeded live post");
        let draft = create_test_post(&posts, PostStatus::Draft, "contributor-draft").await;

        let mut rx = events::subscribe();
        posts
            .update(
                draft.id,
                UpdatePost {
                    title: Some("Contributor Draft Edited".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("update draft");
        let save_event = next_post_event(&mut rx, draft.id).await;
        assert_eq!(
            save_event,
            events::Event::Updated(events::PostUpdated {
                post_id: draft.id,
                was_public: false,
                prior_public_path: None,
                listing_changed: true,
            })
        );

        let (urls, purged_all) =
            run_purge_edge(&db, &posts, &save_event, std::slice::from_ref(&linked_live)).await;
        assert!(!purged_all);
        for expected in [
            "https://site/post/contributor-draft",
            "https://site/",
            "https://site/feed.xml",
            "https://site/atom.xml",
            "https://site/post/fresh-post",
        ] {
            assert!(
                urls.contains(&expected.to_owned()),
                "base purge must still include {expected}: {urls:?}"
            );
        }
        assert!(
            !urls.contains(&"https://site/blog".to_owned())
                && !urls.contains(&"https://site/library".to_owned()),
            "draft-only save must not purge composed listing pages: {urls:?}"
        );

        posts.trash(draft.id).await.expect("trash draft");
        let trash_event = next_post_event(&mut rx, draft.id).await;
        assert_eq!(
            trash_event,
            events::Event::Trashed(events::PostTrashed {
                post_id: draft.id,
                was_public: false,
                prior_public_path: None,
            })
        );
        let (trash_urls, trash_all) = run_purge_edge(
            &db,
            &posts,
            &trash_event,
            std::slice::from_ref(&linked_live),
        )
        .await;
        assert!(!trash_all);
        assert!(
            trash_urls.contains(&"https://site/post/contributor-draft".to_owned()),
            "{trash_urls:?}"
        );
        assert!(
            !trash_urls.contains(&"https://site/blog".to_owned())
                && !trash_urls.contains(&"https://site/library".to_owned()),
            "trashing a never-published draft must not purge composed listing pages: {trash_urls:?}"
        );
    }

    #[tokio::test]
    async fn live_entry_turned_draft_still_evicts_its_listings() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let live = create_test_post(&posts, PostStatus::Published, "live-entry").await;

        let mut rx = events::subscribe();
        posts
            .update(
                live.id,
                UpdatePost {
                    status: Some(PostStatus::Draft),
                    ..Default::default()
                },
            )
            .await
            .expect("unpublish to draft");
        let event = next_post_event(&mut rx, live.id).await;
        assert_eq!(
            event,
            events::Event::Updated(events::PostUpdated {
                post_id: live.id,
                was_public: true,
                prior_public_path: Some("live-entry".to_owned()),
                listing_changed: true,
            })
        );

        let (urls, purged_all) = run_purge_edge(&db, &posts, &event, &[]).await;
        assert!(!purged_all);
        for expected in [
            "https://site/post/live-entry",
            "https://site/",
            "https://site/feed.xml",
            "https://site/atom.xml",
            "https://site/blog",
            "https://site/library",
        ] {
            assert!(
                urls.contains(&expected.to_owned()),
                "live-to-draft change must purge {expected}: {urls:?}"
            );
        }
    }

    #[tokio::test]
    async fn live_entry_slug_change_private_or_trash_still_evicts_its_listings() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let live = create_test_post(&posts, PostStatus::Published, "live-entry-2").await;

        let mut rx = events::subscribe();
        posts
            .update(
                live.id,
                UpdatePost {
                    slug: Some("live-entry-renamed".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("rename live slug");
        let slug_event = next_post_event(&mut rx, live.id).await;
        let (slug_urls, _) = run_purge_edge(&db, &posts, &slug_event, &[]).await;
        assert!(slug_urls.contains(&"https://site/post/live-entry-renamed".to_owned()));
        assert!(slug_urls.contains(&"https://site/blog".to_owned()));

        posts
            .update(
                live.id,
                UpdatePost {
                    status: Some(PostStatus::Private),
                    ..Default::default()
                },
            )
            .await
            .expect("make private");
        let priv_event = next_post_event(&mut rx, live.id).await;
        assert_eq!(
            priv_event,
            events::Event::Updated(events::PostUpdated {
                post_id: live.id,
                was_public: true,
                prior_public_path: Some("live-entry-renamed".to_owned()),
                listing_changed: true,
            })
        );
        let (priv_urls, _) = run_purge_edge(&db, &posts, &priv_event, &[]).await;
        assert!(priv_urls.contains(&"https://site/blog".to_owned()));

        posts
            .update(
                live.id,
                UpdatePost {
                    status: Some(PostStatus::Published),
                    ..Default::default()
                },
            )
            .await
            .expect("republish before trash");
        let _ = next_post_event(&mut rx, live.id).await;
        posts.trash(live.id).await.expect("trash live post");
        let trash_event = next_post_event(&mut rx, live.id).await;
        assert_eq!(
            trash_event,
            events::Event::Trashed(events::PostTrashed {
                post_id: live.id,
                was_public: true,
                prior_public_path: Some("live-entry-renamed".to_owned()),
            })
        );
        let (trash_urls, _) = run_purge_edge(&db, &posts, &trash_event, &[]).await;
        assert!(trash_urls.contains(&"https://site/blog".to_owned()));
    }

    async fn create_typed_post(
        posts: &vyasa_core::post::PostService,
        post_type: vyasa_db::content_models::PostType,
        status: vyasa_db::content_models::PostStatus,
        slug: &str,
        title: &str,
        parent_id: Option<i64>,
    ) -> vyasa_db::content_models::PostRow {
        use vyasa_core::block::{Block, BlockDocument, BlockKind};
        posts
            .create(vyasa_core::post::CreatePost {
                post_type,
                status,
                title: title.to_owned(),
                slug: Some(slug.to_owned()),
                content: BlockDocument::new(vec![Block::new(
                    BlockKind::Paragraph,
                    serde_json::json!({"text": slug}),
                )]),
                excerpt: None,
                author_id: 1,
                parent_id,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: None,
                position: None,
            })
            .await
            .expect("create typed post")
    }

    async fn wait_for_row_lock_waiter(pool: &sqlx::PgPool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND wait_event_type = 'Lock'
                       AND wait_event = 'transactionid'
                 )",
            )
            .fetch_one(pool)
            .await
            .expect("check pg_stat_activity");
            if waiting {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for plugin update_post to block on row lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn non_public_hierarchical_parent_rename_purges_front_feeds_cards_and_listings() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let ty = PostType::register("guide-edge-purge").expect("register hierarchical type");
        PostType::set_traits("guide-edge-purge", true, None).expect("set hierarchical traits");

        let parent = create_typed_post(
            &posts,
            ty,
            PostStatus::Draft,
            "old-section",
            "Old Section",
            None,
        )
        .await;
        let child = create_typed_post(
            &posts,
            ty,
            PostStatus::Published,
            "getting-started",
            "Getting Started",
            Some(parent.id),
        )
        .await;

        let cards = crate::social_card::SocialCards::new(1 << 20);
        cards.record_served_for_test(child.id, ty.as_str(), "0123456789abcdef");

        let mut rx = events::subscribe();
        posts
            .update(
                parent.id,
                UpdatePost {
                    slug: Some("new-section".into()),
                    title: Some("New Section".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("rename draft parent");
        let event = next_post_event(&mut rx, parent.id).await;
        assert_eq!(
            event,
            events::Event::Updated(events::PostUpdated {
                post_id: parent.id,
                was_public: false,
                prior_public_path: None,
                listing_changed: true,
            })
        );
        let child_after = posts.get(child.id).await.expect("reload child");
        assert_eq!(
            child_after.path.as_deref(),
            Some("new-section/getting-started"),
            "renaming non-public parent must rewrite published descendant path"
        );

        let recording = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = recording.clone();
        let themes = vyasa_db::repo::themes::ThemesRepo::new(db.pool().clone());
        let theme_bundle = crate::public::routes::BundleCache::default();
        let plugin_surface = crate::plugin_surface::PluginSurface::new();
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        purge_edge(
            &purger,
            &posts,
            &themes,
            &theme_bundle,
            &plugin_surface,
            false,
            &cards,
            &event,
            Some("https://site/"),
            &pattern,
            &[],
        )
        .await;
        assert!(!recording.all.load(std::sync::atomic::Ordering::SeqCst));
        let urls = recording.urls.lock().unwrap().clone();
        let expected_card = format!("https://site/_card/{}-0123456789abcdef.png", child.id);
        for expected in [
            "https://site/",
            "https://site/feed.xml",
            "https://site/atom.xml",
            "https://site/blog",
            "https://site/library",
            expected_card.as_str(),
        ] {
            assert!(
                urls.contains(&expected.to_owned()),
                "hierarchical non-public parent rename must purge {expected}: {urls:?}"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_publish_during_plugin_draft_save_still_evicts_listings() {
        use vyasa_plugins::broker::Broker;
        use vyasa_plugins::hostdata::{self, Ctx, NewPost, PostPatch};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let pool = db.pool().clone();

        let plugins_repo = vyasa_db::repo::PluginsRepo::new(pool.clone());
        let plugin = plugins_repo
            .create(
                "race-writer",
                "0.1.0",
                b"{}",
                "aa",
                &serde_json::json!(["db:write:posts"]),
            )
            .await
            .expect("create plugin");
        let broker = Arc::new(Broker::new(plugins_repo, pool.clone()));
        let plugin_ctx = Ctx {
            broker: &broker,
            pool: &pool,
            plugin_id: plugin.id,
            task: false,
        };

        let post_u64 = hostdata::create_post(
            &plugin_ctx,
            NewPost {
                post_type: String::from("post"),
                title: String::from("Plugin Draft"),
                slug: String::from("plugin-race-draft"),
                body_html: String::from("<p>initial</p>"),
                excerpt: String::new(),
                status: String::from("draft"),
            },
        )
        .await
        .expect("create plugin draft");
        let post_id = i64::try_from(post_u64).expect("post id");

        let mut rx = events::subscribe();

        // Hold a row lock publishing the post concurrently before the plugin
        // saves its draft patch.
        let mut publish_tx = pool.begin().await.expect("begin publish tx");
        sqlx::query("UPDATE posts SET status = 'published', published_at = now() WHERE id = $1")
            .bind(post_id)
            .execute(&mut *publish_tx)
            .await
            .expect("publish inside tx");

        let task_pool = pool.clone();
        let task_broker = Arc::clone(&broker);
        let plugin_id = plugin.id;
        let update_handle = tokio::spawn(async move {
            let task_ctx = Ctx {
                broker: &task_broker,
                pool: &task_pool,
                plugin_id,
                task: false,
            };
            hostdata::update_post(
                &task_ctx,
                post_u64,
                PostPatch {
                    title: Some(String::from("Plugin Draft Overwrite")),
                    body_html: None,
                    excerpt: None,
                    status: Some(String::from("draft")),
                },
            )
            .await
        });

        wait_for_row_lock_waiter(&pool).await;
        publish_tx.commit().await.expect("commit publish tx");
        update_handle
            .await
            .expect("join update task")
            .expect("plugin update ok");

        let event = next_post_event(&mut rx, post_id).await;
        assert_eq!(
            event,
            events::Event::Updated(events::PostUpdated {
                post_id,
                was_public: true,
                prior_public_path: Some("plugin-race-draft".to_owned()),
                listing_changed: true,
            })
        );
        let reloaded = posts.get(post_id).await.expect("reload post");
        assert_eq!(reloaded.status, vyasa_db::content_models::PostStatus::Draft);

        let (urls, purged_all) = run_purge_edge(&db, &posts, &event, &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/blog".to_owned())
                && urls.contains(&"https://site/library".to_owned()),
            "concurrent publish overwritten by plugin draft save must evict listings: {urls:?}"
        );
    }

    #[tokio::test]
    async fn plugin_emitted_publish_for_draft_does_not_discover_listings() {
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let draft = create_test_post(&posts, PostStatus::Draft, "spoofed-publish-draft").await;

        let spoofed = events::Event::Published(events::PostPublished {
            post_id: draft.id,
            author_id: 0,
        });
        assert!(
            !affects_public_listing_row(&spoofed, &draft, false),
            "published announcement for a draft row must not trigger listing discovery"
        );

        // Even for a hierarchical draft, an unverified Published announcement
        // must not trigger listing discovery when the row is not published.
        let ty = PostType::register("guide-spoof-check").expect("register type");
        PostType::set_traits("guide-spoof-check", true, None).expect("set traits");
        let mut hier_draft = draft.clone();
        hier_draft.post_type = ty;
        assert!(
            !affects_public_listing_row(&spoofed, &hier_draft, true),
            "published announcement for a hierarchical draft must not discover listings"
        );

        let (urls, purged_all) = run_purge_edge(&db, &posts, &spoofed, &[]).await;
        assert!(!purged_all);
        assert!(
            !urls.contains(&"https://site/blog".to_owned())
                && !urls.contains(&"https://site/library".to_owned()),
            "spoofed publish event for draft must not purge composed listing pages: {urls:?}"
        );
    }

    struct LagOrderQueries {
        cache: Arc<RenderCache>,
        cache_key: String,
        forgot_count: std::sync::atomic::AtomicUsize,
        cache_still_warm_on_forget: std::sync::atomic::AtomicBool,
    }

    impl vyasa_themes::ContentQueries for LagOrderQueries {
        fn entries<'a>(
            &'a self,
            _: &'a str,
            _: vyasa_themes::dynblocks::EntrySort,
            _: u32,
            _: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<vyasa_themes::dynblocks::PostCardData>, String>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn categories<'a>(
            &'a self,
            _: bool,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<vyasa_themes::dynblocks::TermLinkData>, String>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn popular_tags<'a>(
            &'a self,
            _: u32,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<vyasa_themes::dynblocks::TermLinkData>, String>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn monthly_archives<'a>(
            &'a self,
            _: u32,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<vyasa_themes::dynblocks::MonthArchiveData>, String>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn navigation_menu<'a>(
            &'a self,
            _: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(String::new())))
        }

        fn page_tree<'a>(
            &'a self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<vyasa_themes::PageNodeData>, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn forget_trees(&self) {
            // Trees must be forgotten before rendered HTML is invalidated.
            let warm = self.cache.get(&self.cache_key).is_some();
            self.cache_still_warm_on_forget
                .store(warm, std::sync::atomic::Ordering::SeqCst);
            self.forgot_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn approved_comments<'a>(
            &'a self,
            _: i64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<vyasa_themes::dynblocks::CommentNodeData>, String>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
    }

    #[tokio::test]
    async fn lagged_recv_forgets_trees_before_clearing_render_cache_and_edge() {
        let cache = Arc::new(RenderCache::new(1 << 20, 300));
        let key = "theme:1:/docs/intro".to_owned();
        cache.insert(&key, vyasa_themes::cache::CachedPage::new("<p>cached</p>"));
        assert!(cache.get(&key).is_some());

        let queries = LagOrderQueries {
            cache: Arc::clone(&cache),
            cache_key: key.clone(),
            forgot_count: std::sync::atomic::AtomicUsize::new(0),
            cache_still_warm_on_forget: std::sync::atomic::AtomicBool::new(false),
        };
        let recording = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = recording.clone();

        // Overflow a capacity-1 channel so `rx.recv()` yields `RecvError::Lagged`,
        // then delivers the surviving event.
        let (tx, mut rx) = tokio::sync::broadcast::channel(1);
        tx.send(events::Event::MenuChanged).expect("send 1");
        tx.send(events::Event::MenuChanged).expect("send 2");
        let last = published(99);
        tx.send(last.clone()).expect("send 3");
        drop(tx);

        let received = recv_or_recover_lag(&mut rx, &queries, Some(&cache), None, &purger).await;
        assert_eq!(received, Some(last));
        assert_eq!(
            queries
                .forgot_count
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "lag recovery must forget cached navigation trees"
        );
        assert!(
            queries
                .cache_still_warm_on_forget
                .load(std::sync::atomic::Ordering::SeqCst),
            "trees must be forgotten before the render cache is invalidated"
        );
        assert!(
            cache.get(&key).is_none(),
            "lag recovery must invalidate the render cache"
        );
        assert!(
            recording.all.load(std::sync::atomic::Ordering::SeqCst),
            "lag recovery must trigger an edge purge_all"
        );
    }

    #[tokio::test]
    async fn late_withdrawal_after_draft_rename_still_purges_old_public_path() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let live = create_test_post(&posts, PostStatus::Published, "public-before-rename").await;

        let mut rx = events::subscribe();
        // Withdraw to draft, then rename the draft BEFORE either event is
        // processed by the edge invalidator.
        posts
            .update(
                live.id,
                UpdatePost {
                    status: Some(PostStatus::Draft),
                    ..Default::default()
                },
            )
            .await
            .expect("withdraw to draft");
        let withdraw_event = next_post_event(&mut rx, live.id).await;
        posts
            .update(
                live.id,
                UpdatePost {
                    slug: Some("draft-after-rename".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("rename draft");
        let rename_event = next_post_event(&mut rx, live.id).await;

        // Now process both events late, when the DB row already holds the new slug.
        let (withdraw_urls, withdraw_all) = run_purge_edge(&db, &posts, &withdraw_event, &[]).await;
        assert!(!withdraw_all);
        assert!(
            withdraw_urls.contains(&"https://site/post/public-before-rename".to_owned()),
            "late withdrawal must purge the old public URL: {withdraw_urls:?}"
        );
        assert!(
            withdraw_urls.contains(&"https://site/post/draft-after-rename".to_owned()),
            "late withdrawal also purges current path: {withdraw_urls:?}"
        );
        assert!(
            withdraw_urls.contains(&"https://site/blog".to_owned())
                && withdraw_urls.contains(&"https://site/library".to_owned()),
            "late withdrawal must still evict listings: {withdraw_urls:?}"
        );

        let (rename_urls, rename_all) = run_purge_edge(&db, &posts, &rename_event, &[]).await;
        assert!(!rename_all);
        assert!(
            !rename_urls.contains(&"https://site/blog".to_owned())
                && !rename_urls.contains(&"https://site/library".to_owned()),
            "subsequent draft rename must not discover listings: {rename_urls:?}"
        );
    }

    #[tokio::test]
    async fn plugin_draft_creation_of_hierarchical_type_does_not_purge_listings() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let ty = PostType::register("guide-draft-gate").expect("register hierarchical type");
        PostType::set_traits("guide-draft-gate", true, None).expect("set hierarchical traits");

        let mut rx = events::subscribe();
        let draft = create_typed_post(
            &posts,
            ty,
            PostStatus::Draft,
            "new-doc-draft",
            "New Doc Draft",
            None,
        )
        .await;
        let create_event = next_post_event(&mut rx, draft.id).await;
        let (draft_urls, draft_all) = run_purge_edge(&db, &posts, &create_event, &[]).await;
        assert!(!draft_all);
        assert!(
            !draft_urls.contains(&"https://site/blog".to_owned())
                && !draft_urls.contains(&"https://site/library".to_owned()),
            "creating a standalone hierarchical draft must not purge listings: {draft_urls:?}"
        );

        // Publish then withdraw the same hierarchical entry: withdrawal must purge listings.
        posts
            .update(
                draft.id,
                UpdatePost {
                    status: Some(PostStatus::Published),
                    ..Default::default()
                },
            )
            .await
            .expect("publish doc");
        let _ = next_post_event(&mut rx, draft.id).await;
        posts
            .update(
                draft.id,
                UpdatePost {
                    status: Some(PostStatus::Draft),
                    ..Default::default()
                },
            )
            .await
            .expect("withdraw doc");
        let withdraw_event = next_post_event(&mut rx, draft.id).await;
        let (withdraw_urls, withdraw_all) = run_purge_edge(&db, &posts, &withdraw_event, &[]).await;
        assert!(!withdraw_all);
        assert!(
            withdraw_urls.contains(&"https://site/blog".to_owned())
                && withdraw_urls.contains(&"https://site/library".to_owned()),
            "withdrawing a public hierarchical entry must purge listings: {withdraw_urls:?}"
        );
    }

    async fn activate_theme_with_layout(
        db: &vyasa_testkit::TestDb,
        name: &str,
        layout: serde_json::Value,
    ) {
        let themes = vyasa_db::repo::themes::ThemesRepo::new(db.pool().clone());
        themes
            .insert_version(
                name,
                1,
                serde_json::json!({"version": 1}),
                layout,
                None,
                None,
                None,
            )
            .await
            .expect("insert theme");
        themes.set_active(name, 1).await.expect("activate theme");
    }

    #[tokio::test]
    async fn theme_type_layout_with_listing_purges_custom_entry_with_empty_own_layout() {
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let ty = PostType::register("hub-theme-listing").expect("register custom type");
        activate_theme_with_layout(
            &db,
            "theme-type-listing",
            serde_json::json!({
                "types": {
                    "hub-theme-listing": [{"id": "feed", "kind": "latest-posts"}]
                }
            }),
        )
        .await;

        let entry = create_typed_post(
            &posts,
            ty,
            PostStatus::Published,
            "all-updates",
            "All Updates",
            None,
        )
        .await;
        assert!(entry.layout.is_none());

        let (urls, purged_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/hub-theme-listing/all-updates".to_owned()),
            "custom entry inheriting theme listing type layout must be purged: {urls:?}"
        );
    }

    #[tokio::test]
    async fn plugin_type_layout_with_listing_purges_custom_entry_with_empty_own_layout() {
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let ty = PostType::register("hub-plugin-listing").expect("register custom type");

        let plugin_surface = crate::plugin_surface::PluginSurface::new();
        plugin_surface
            .insert_type_layout_for_test(
                "hub-plugin-listing",
                vec![vyasa_themes::Section::new("list", "collection")],
            )
            .await;

        let _entry = create_typed_post(
            &posts,
            ty,
            PostStatus::Published,
            "catalog-home",
            "Catalog Home",
            None,
        )
        .await;

        let (urls, purged_all) =
            run_purge_edge_with(&db, &posts, &plugin_surface, &published(10), &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/hub-plugin-listing/catalog-home".to_owned()),
            "custom entry inheriting plugin listing type layout must be purged: {urls:?}"
        );
    }

    #[tokio::test]
    async fn custom_entry_own_non_listing_layout_beats_listing_type_layout() {
        use vyasa_core::block::{Block, BlockDocument, BlockKind};
        use vyasa_core::post::CreatePost;
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let ty = PostType::register("hub-own-wins").expect("register custom type");
        activate_theme_with_layout(
            &db,
            "theme-own-wins",
            serde_json::json!({
                "types": {
                    "hub-own-wins": [{"id": "feed", "kind": "latest-posts"}]
                }
            }),
        )
        .await;

        let _custom_override = posts
            .create(CreatePost {
                post_type: ty,
                status: PostStatus::Published,
                title: "Static Landing".into(),
                slug: Some("static-landing".into()),
                content: BlockDocument::new(vec![Block::new(
                    BlockKind::Paragraph,
                    serde_json::json!({"text": "static"}),
                )]),
                excerpt: None,
                author_id: 1,
                parent_id: None,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: Some(serde_json::json!([{"id": "hero", "kind": "hero"}])),
                position: None,
            })
            .await
            .expect("create custom entry with own non-listing layout");

        let (urls, purged_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(!purged_all);
        assert!(
            !urls.contains(&"https://site/hub-own-wins/static-landing".to_owned()),
            "own non-listing layout must override listing type layout: {urls:?}"
        );
    }

    #[tokio::test]
    async fn draft_save_of_unrelated_post_does_not_purge_type_layout_listings() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let ty = PostType::register("hub-draft-gate").expect("register custom type");
        activate_theme_with_layout(
            &db,
            "theme-draft-gate",
            serde_json::json!({
                "types": {
                    "hub-draft-gate": [{"id": "feed", "kind": "latest-posts"}]
                }
            }),
        )
        .await;
        let _listing_entry = create_typed_post(
            &posts,
            ty,
            PostStatus::Published,
            "news-hub",
            "News Hub",
            None,
        )
        .await;

        let draft = create_test_post(&posts, PostStatus::Draft, "never-public-draft").await;
        let mut rx = events::subscribe();
        posts
            .update(
                draft.id,
                UpdatePost {
                    title: Some("Draft Edit".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("save draft");
        let save_event = next_post_event(&mut rx, draft.id).await;

        let (urls, purged_all) = run_purge_edge(&db, &posts, &save_event, &[]).await;
        assert!(!purged_all);
        assert!(
            !urls.contains(&"https://site/hub-draft-gate/news-hub".to_owned())
                && !urls.contains(&"https://site/blog".to_owned())
                && !urls.contains(&"https://site/library".to_owned()),
            "draft save of unrelated never-public post must not purge type-layout listings: {urls:?}"
        );
    }

    #[tokio::test]
    async fn theme_page_template_with_listing_purges_page_with_empty_own_layout() {
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        activate_theme_with_layout(
            &db,
            "theme-page-listing",
            serde_json::json!({
                "page": [
                    {"id": "header", "kind": "header"},
                    {"id": "feed", "kind": "latest-posts"},
                    {"id": "footer", "kind": "footer"}
                ]
            }),
        )
        .await;

        let plain = create_typed_post(
            &posts,
            PostType::Page,
            PostStatus::Published,
            "plain-blog",
            "Plain Blog",
            None,
        )
        .await;
        assert!(plain.layout.is_none());

        let (urls, purged_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/plain-blog".to_owned()),
            "page with empty own layout under listing `page` template must be purged: {urls:?}"
        );

        // Draft save of an unrelated never-public post must still skip listing purges.
        let draft = create_test_post(&posts, PostStatus::Draft, "never-public-page-gate").await;
        let mut rx = events::subscribe();
        posts
            .update(
                draft.id,
                vyasa_core::post::UpdatePost {
                    title: Some("Draft Tweak".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("save draft");
        let draft_event = next_post_event(&mut rx, draft.id).await;
        let (draft_urls, draft_all) = run_purge_edge(&db, &posts, &draft_event, &[]).await;
        assert!(!draft_all);
        assert!(
            !draft_urls.contains(&"https://site/plain-blog".to_owned())
                && !draft_urls.contains(&"https://site/blog".to_owned()),
            "draft save of unrelated never-public post must not purge template-inherited listing pages: {draft_urls:?}"
        );
    }

    #[tokio::test]
    async fn theme_single_template_with_collection_purges_custom_type_without_type_tree() {
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let fallback_ty =
            PostType::register("book-single-fallback").expect("register fallback custom type");
        let overridden_ty =
            PostType::register("book-single-override").expect("register overridden custom type");
        activate_theme_with_layout(
            &db,
            "theme-single-collection",
            serde_json::json!({
                "single": [
                    {"id": "header", "kind": "header"},
                    {"id": "related-grid", "kind": "collection"},
                    {"id": "footer", "kind": "footer"}
                ],
                "types": {
                    "book-single-override": [
                        {"id": "body", "kind": "post-content"}
                    ]
                }
            }),
        )
        .await;

        let _fallback_entry = create_typed_post(
            &posts,
            fallback_ty,
            PostStatus::Published,
            "rust-guide",
            "Rust Guide",
            None,
        )
        .await;
        let _overridden_entry = create_typed_post(
            &posts,
            overridden_ty,
            PostStatus::Published,
            "static-book",
            "Static Book",
            None,
        )
        .await;

        let (urls, purged_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/book-single-fallback/rust-guide".to_owned()),
            "custom entry with no type tree under listing `single` template must be purged: {urls:?}"
        );
        assert!(
            urls.contains(&"https://site/book-single-override/static-book".to_owned()),
            "custom entry rendered through listing `single` template still resolves `single` regions: {urls:?}"
        );
    }

    #[tokio::test]
    async fn own_layout_page_with_sidebar_left_listing_in_page_template_is_discovered() {
        use vyasa_core::block::{Block, BlockDocument, BlockKind};
        use vyasa_core::post::CreatePost;
        use vyasa_db::content_models::{PostStatus, PostType};

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        activate_theme_with_layout(
            &db,
            "theme-page-sidebar-listing",
            serde_json::json!({
                "page": [
                    {"id": "header", "kind": "header"},
                    {"id": "sidebar_left", "kind": "latest-posts"},
                    {"id": "body", "kind": "post-content"},
                    {"id": "footer", "kind": "footer"}
                ]
            }),
        )
        .await;

        let _plain = create_typed_post(
            &posts,
            PostType::Page,
            PostStatus::Published,
            "inheriting-page",
            "Inheriting Page",
            None,
        )
        .await;
        let _own_static = posts
            .create(CreatePost {
                post_type: PostType::Page,
                status: PostStatus::Published,
                title: "Custom Static".into(),
                slug: Some("custom-static".into()),
                content: BlockDocument::new(vec![Block::new(
                    BlockKind::Paragraph,
                    serde_json::json!({"text": "static"}),
                )]),
                excerpt: None,
                author_id: 1,
                parent_id: None,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: Some(serde_json::json!([{"id": "hero", "kind": "hero"}])),
                position: None,
            })
            .await
            .expect("create page with own non-listing layout");

        let (urls, purged_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/inheriting-page".to_owned()),
            "page without own layout must inherit listing `page` template: {urls:?}"
        );
        assert!(
            urls.contains(&"https://site/custom-static".to_owned()),
            "page with own non-listing body layout still resolves `page` template regions (`sidebar_left`): {urls:?}"
        );
    }

    #[tokio::test]
    async fn flat_archive_latest_posts_and_collection_trigger_zone_fallback() {
        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;

        // Flat `archive` with `latest-posts` (any id) is resolved into
        // `regions` by `resolve_sections` and triggers the zone fallback.
        activate_theme_with_layout(
            &db,
            "theme-archive-flat",
            serde_json::json!({
                "archive": [
                    {"id": "header", "kind": "header"},
                    {"id": "posts", "kind": "latest-posts"},
                    {"id": "footer", "kind": "footer"}
                ]
            }),
        )
        .await;
        let (flat_urls, flat_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(
            flat_all,
            "flat archive with latest-posts region must trigger zone fallback"
        );
        assert!(
            flat_urls.contains(&"https://site/blog".to_owned()),
            "targeted listing URLs are still purged alongside zone fallback: {flat_urls:?}"
        );

        // An `archive` template with a `collection` block also triggers zone fallback.
        activate_theme_with_layout(
            &db,
            "theme-archive-collection",
            serde_json::json!({
                "archive": [
                    {"id": "header", "kind": "header"},
                    {"id": "featured", "kind": "collection"},
                    {"id": "footer", "kind": "footer"}
                ]
            }),
        )
        .await;
        let (urls, collection_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(
            collection_all,
            "archive template with collection block must trigger zone fallback"
        );
        assert!(
            urls.contains(&"https://site/blog".to_owned()),
            "targeted listing URLs are still purged alongside zone fallback: {urls:?}"
        );
    }

    #[tokio::test]
    async fn theme_builtin_types_post_does_not_suppress_single_listing() {
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let _other_post = create_test_post(&posts, PostStatus::Published, "second-post").await;

        // A theme carrying a built-in `types.post` non-listing tree (which the
        // renderer ignores) alongside a listing `single` template must keep
        // published `post` entries as listing candidates.
        activate_theme_with_layout(
            &db,
            "theme-types-post-non-listing",
            serde_json::json!({
                "single": [
                    {"id": "header", "kind": "header"},
                    {"id": "sidebar_right", "kind": "latest-posts"},
                    {"id": "footer", "kind": "footer"}
                ],
                "types": {
                    "post": [
                        {"id": "body", "kind": "post-content"}
                    ]
                }
            }),
        )
        .await;
        let (urls, purged_all) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/post/second-post".to_owned()),
            "`types.post` must not exclude posts from a listing `single` template: {urls:?}"
        );

        // Conversely, `types.post` with a listing block under a non-listing
        // `single` template is ignored by the renderer and must not pull posts.
        activate_theme_with_layout(
            &db,
            "theme-types-post-listing-ignored",
            serde_json::json!({
                "single": [
                    {"id": "header", "kind": "header"},
                    {"id": "body", "kind": "post-content"},
                    {"id": "footer", "kind": "footer"}
                ],
                "types": {
                    "post": [
                        {"id": "feed", "kind": "latest-posts"}
                    ]
                }
            }),
        )
        .await;
        let (urls2, purged_all2) = run_purge_edge(&db, &posts, &published(10), &[]).await;
        assert!(!purged_all2);
        assert!(
            !urls2.contains(&"https://site/post/second-post".to_owned()),
            "`types.post` listing tree is ignored for built-in posts: {urls2:?}"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn plugin_save_without_listing_visible_change_does_not_zone_purge() {
        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;

        // Active theme whose `archive` template triggers the zone fallback on
        // listing-affecting events.
        activate_theme_with_layout(
            &db,
            "theme-archive-fallback-plugin-save",
            serde_json::json!({
                "archive": [
                    {"id": "header", "kind": "header"},
                    {"id": "posts", "kind": "latest-posts"},
                    {"id": "footer", "kind": "footer"}
                ]
            }),
        )
        .await;

        let plugins = vyasa_db::repo::PluginsRepo::new(db.pool().clone());
        let plugin = plugins
            .create(
                "plugin-body-edit",
                "0.1.0",
                b"{}",
                "aa",
                &serde_json::json!(["db:write:posts", "db:publish:posts"]),
            )
            .await
            .expect("create plugin");
        let broker = vyasa_plugins::broker::Broker::new(plugins, db.pool().clone());
        let ctx = vyasa_plugins::hostdata::Ctx {
            broker: &broker,
            pool: db.pool(),
            plugin_id: plugin.id,
            task: false,
        };

        sqlx::query("UPDATE users SET email_verified_at = now() WHERE id = 1")
            .execute(db.pool())
            .await
            .expect("verify admin");

        // Plugin creates a published post with an explicit excerpt.
        let created_id = vyasa_plugins::hostdata::create_post(
            &ctx,
            vyasa_plugins::hostdata::NewPost {
                post_type: "post".into(),
                title: "Owned Post".into(),
                slug: "owned-post".into(),
                body_html: "<p>Initial body</p>".into(),
                excerpt: "Fixed card summary".into(),
                status: "published".into(),
            },
        )
        .await
        .expect("create owned post");
        let post_id = i64::try_from(created_id).unwrap();

        // A no-op plugin save changes neither rendered fields nor `updated_at`:
        // must NOT trigger zone fallback or listing fan-out, while keeping
        // the targeted entry URLs (`/post/owned-post`, `/`, feeds).
        let mut rx = events::subscribe();
        vyasa_plugins::hostdata::update_post(
            &ctx,
            created_id,
            vyasa_plugins::hostdata::PostPatch {
                title: Some("Owned Post".into()),
                body_html: None,
                excerpt: Some("Fixed card summary".into()),
                status: None,
            },
        )
        .await
        .expect("no-op plugin save");
        let noop_event = next_post_event(&mut rx, post_id).await;
        assert_eq!(
            noop_event,
            events::Event::Updated(events::PostUpdated {
                post_id,
                was_public: true,
                prior_public_path: Some("owned-post".to_owned()),
                listing_changed: false,
            })
        );
        let (noop_urls, noop_all) = run_purge_edge(&db, &posts, &noop_event, &[]).await;
        assert!(!noop_all, "no-op plugin save must not zone-purge");
        assert!(
            noop_urls.contains(&"https://site/post/owned-post".to_owned()),
            "targeted entry URL must still be purged: {noop_urls:?}"
        );
        assert!(
            !noop_urls.contains(&"https://site/blog".to_owned()),
            "unrelated listing page must not fan out on no-op save: {noop_urls:?}"
        );

        // A body-only edit advances `updated_at`, which changes `collection`
        // blocks sorted by `"updated"`, so even with an explicit excerpt it
        // sets `listing_changed: true` and invalidates listing pages.
        vyasa_plugins::hostdata::update_post(
            &ctx,
            created_id,
            vyasa_plugins::hostdata::PostPatch {
                title: None,
                body_html: Some("<p>Updated body copy only</p>".into()),
                excerpt: None,
                status: None,
            },
        )
        .await
        .expect("body-only plugin save");
        let body_event = next_post_event(&mut rx, post_id).await;
        assert_eq!(
            body_event,
            events::Event::Updated(events::PostUpdated {
                post_id,
                was_public: true,
                prior_public_path: Some("owned-post".to_owned()),
                listing_changed: true,
            })
        );
        let (body_urls, body_all) = run_purge_edge(&db, &posts, &body_event, &[]).await;
        assert!(
            body_all,
            "body-only edit advancing updated_at must trigger archive zone fallback"
        );
        assert!(
            body_urls.contains(&"https://site/blog".to_owned()),
            "body-only edit advancing updated_at must purge listing pages: {body_urls:?}"
        );

        // Changing the title IS listing-visible and triggers both listing
        // discovery and the archive zone fallback.
        vyasa_plugins::hostdata::update_post(
            &ctx,
            created_id,
            vyasa_plugins::hostdata::PostPatch {
                title: Some("Renamed Owned Post".into()),
                body_html: None,
                excerpt: None,
                status: None,
            },
        )
        .await
        .expect("title plugin save");
        let title_event = next_post_event(&mut rx, post_id).await;
        assert_eq!(
            title_event,
            events::Event::Updated(events::PostUpdated {
                post_id,
                was_public: true,
                prior_public_path: Some("owned-post".to_owned()),
                listing_changed: true,
            })
        );
        let (title_urls, title_all) = run_purge_edge(&db, &posts, &title_event, &[]).await;
        assert!(
            title_all,
            "listing-visible title edit must trigger archive zone fallback"
        );
        assert!(
            title_urls.contains(&"https://site/blog".to_owned()),
            "listing-visible title edit must purge listing pages: {title_urls:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_rename_during_withdrawal_emits_committed_prior_public_path() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let live = create_test_post(&posts, PostStatus::Published, "addr-a").await;
        let post_id = live.id;

        // Transaction 2 locks the row and renames `addr-a` -> `addr-b` while
        // keeping `status = 'published'`, without committing yet.
        let mut tx2 = db.pool().begin().await.expect("begin rename tx");
        let _: (i64,) = sqlx::query_as("SELECT id FROM posts WHERE id = $1 FOR UPDATE")
            .bind(post_id)
            .fetch_one(&mut *tx2)
            .await
            .expect("lock post row");
        sqlx::query("UPDATE posts SET slug = 'addr-b' WHERE id = $1")
            .bind(post_id)
            .execute(&mut *tx2)
            .await
            .expect("rename slug in uncommitted tx");

        let mut rx = events::subscribe();
        let posts_bg = posts.clone();
        // Under READ COMMITTED, `PostService::update` initially reads `addr-a`
        // via `self.posts.get(id)`, then blocks on `tx2`'s row lock inside
        // `PostsRepo::update_with_prior`.
        let withdraw_task = tokio::spawn(async move {
            posts_bg
                .update(
                    post_id,
                    UpdatePost {
                        status: Some(PostStatus::Draft),
                        ..Default::default()
                    },
                )
                .await
        });

        // Wait until the withdrawal transaction is queued on the row lock.
        let mut locked = false;
        for _ in 0..40 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND pid <> pg_backend_pid()
                   AND wait_event_type = 'Lock'
                   AND query LIKE '%SELECT status, slug, path FROM posts WHERE id = $1 FOR UPDATE%'",
            )
            .fetch_one(db.pool())
            .await
            .expect("check lock wait");
            if waiting > 0 {
                locked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(locked, "withdrawal update should block on tx2 row lock");

        // Commit the concurrent rename to `addr-b`; the withdrawal now unblocks
        // and must capture `addr-b` (not stale `addr-a`) as `prior_public_path`.
        tx2.commit().await.expect("commit rename tx");
        withdraw_task
            .await
            .expect("join withdraw task")
            .expect("withdrawal succeeds");

        let withdraw_event = next_post_event(&mut rx, post_id).await;
        assert_eq!(
            withdraw_event,
            events::Event::Updated(events::PostUpdated {
                post_id,
                was_public: true,
                prior_public_path: Some("addr-b".to_owned()),
                listing_changed: true,
            })
        );

        // Even after a later draft rename to `addr-c`, purging the withdrawal
        // event evicts `addr-b` (the address that actually served the entry).
        posts
            .update(
                post_id,
                UpdatePost {
                    slug: Some("addr-c".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("rename draft to addr-c");
        let (urls, purged_all) = run_purge_edge(&db, &posts, &withdraw_event, &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/post/addr-b".to_owned()),
            "late withdrawal purge must evict committed live address addr-b: {urls:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_title_restore_compares_under_lock_and_sets_listing_changed() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let live = create_test_post(&posts, PostStatus::Published, "race-title").await;
        let post_id = live.id;
        let initial_title = live.title.clone();

        // Save A reads `initial_title` before tx2 locks and sets "New Title".
        let mut tx2 = db.pool().begin().await.expect("begin title tx");
        let _: (i64,) = sqlx::query_as("SELECT id FROM posts WHERE id = $1 FOR UPDATE")
            .bind(post_id)
            .fetch_one(&mut *tx2)
            .await
            .expect("lock post");
        sqlx::query("UPDATE posts SET title = 'New Title' WHERE id = $1")
            .bind(post_id)
            .execute(&mut *tx2)
            .await
            .expect("write intermediate title");

        let mut rx = events::subscribe();
        let posts_bg = posts.clone();
        let restore_title = initial_title.clone();
        let save_a = tokio::spawn(async move {
            posts_bg
                .update(
                    post_id,
                    UpdatePost {
                        title: Some(restore_title),
                        ..Default::default()
                    },
                )
                .await
        });

        let mut locked = false;
        for _ in 0..40 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND pid <> pg_backend_pid()
                   AND wait_event_type = 'Lock'
                   AND query LIKE '%SELECT status, slug, path FROM posts WHERE id = $1 FOR UPDATE%'",
            )
            .fetch_one(db.pool())
            .await
            .expect("check lock wait");
            if waiting > 0 {
                locked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(locked, "save A should block on tx2 row lock");

        tx2.commit().await.expect("commit title tx");
        save_a.await.expect("join save A").expect("save A succeeds");

        let ev = next_post_event(&mut rx, post_id).await;
        assert_eq!(
            ev,
            events::Event::Updated(events::PostUpdated {
                post_id,
                was_public: true,
                prior_public_path: Some("race-title".to_owned()),
                listing_changed: true,
            })
        );
        let (urls, _) = run_purge_edge(&db, &posts, &ev, &[]).await;
        assert!(
            urls.contains(&"https://site/blog".to_owned()),
            "restoring prior title after concurrent edit must purge listings: {urls:?}"
        );
    }

    async fn create_guide_type(db: &vyasa_testkit::TestDb) -> vyasa_db::content_models::PostType {
        let slug = "guide-inv";
        let _ = vyasa_db::repo::ContentTypesRepo::new(db.pool().clone())
            .insert(&vyasa_db::repo::NewContentType {
                slug,
                singular: "Guide",
                plural: "Guides",
                description: "",
                public: true,
                has_archive: true,
                hierarchical: true,
            })
            .await
            .expect("create hierarchical guide type");
        if let Some(t) = vyasa_db::content_models::PostType::find_by_base(slug) {
            vyasa_db::content_models::PostType::set_traits(slug, true, None).expect("traits");
            t
        } else {
            let t = vyasa_db::content_models::PostType::register(slug).expect("register guide");
            vyasa_db::content_models::PostType::set_traits(slug, true, None).expect("traits");
            t
        }
    }

    async fn create_guide_entry(
        posts: &vyasa_core::post::PostService,
        post_type: vyasa_db::content_models::PostType,
        status: vyasa_db::content_models::PostStatus,
        slug: &str,
        parent_id: Option<i64>,
    ) -> vyasa_db::content_models::PostRow {
        posts
            .create(vyasa_core::post::CreatePost {
                post_type,
                status,
                title: slug.to_owned(),
                slug: Some(slug.to_owned()),
                content: vyasa_core::block::BlockDocument::new(Vec::new()),
                excerpt: None,
                author_id: 1,
                parent_id,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: None,
                position: None,
            })
            .await
            .expect("create guide entry")
    }

    #[tokio::test]
    async fn noop_hierarchical_parent_update_skips_descendant_zone_purge() {
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        activate_theme_with_layout(
            &db,
            "theme-archive-desc-noop",
            serde_json::json!({
                "archive": [
                    {"id": "header", "kind": "header"},
                    {"id": "posts", "kind": "latest-posts"}
                ]
            }),
        )
        .await;
        let guide = create_guide_type(&db).await;

        let parent = create_guide_entry(&posts, guide, PostStatus::Draft, "parent", None).await;
        let _child = create_guide_entry(
            &posts,
            guide,
            PostStatus::Published,
            "child",
            Some(parent.id),
        )
        .await;

        let noop = events::Event::Updated(events::PostUpdated {
            post_id: parent.id,
            was_public: false,
            prior_public_path: None,
            listing_changed: false,
        });
        let (urls, purged_all) = run_purge_edge(&db, &posts, &noop, &[]).await;
        assert!(
            !purged_all,
            "listing_changed=false on hierarchical parent must not trigger descendant zone purge: {urls:?}"
        );

        let real_change = events::Event::Updated(events::PostUpdated {
            post_id: parent.id,
            was_public: false,
            prior_public_path: None,
            listing_changed: true,
        });
        let (_urls2, purged_all2) = run_purge_edge(&db, &posts, &real_change, &[]).await;
        assert!(
            purged_all2,
            "listing_changed=true on non-public parent with published descendant must purge listings"
        );
    }

    #[tokio::test]
    async fn draft_parent_rename_purges_published_descendants_old_public_url() {
        use vyasa_core::post::UpdatePost;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let guide = create_guide_type(&db).await;

        let parent = create_guide_entry(&posts, guide, PostStatus::Draft, "old", None).await;
        let child = create_guide_entry(
            &posts,
            guide,
            PostStatus::Published,
            "intro",
            Some(parent.id),
        )
        .await;

        let mut rx = events::subscribe();
        posts
            .update(
                parent.id,
                UpdatePost {
                    slug: Some("new".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("rename draft parent");

        let child_event = next_post_event(&mut rx, child.id).await;
        assert_eq!(
            child_event,
            events::Event::Updated(events::PostUpdated {
                post_id: child.id,
                was_public: true,
                prior_public_path: Some("old/intro".to_owned()),
                listing_changed: false,
            })
        );
        let (urls, purged_all) = run_purge_edge(&db, &posts, &child_event, &[]).await;
        assert!(!purged_all);
        assert!(
            urls.contains(&"https://site/guide-inv/old/intro".to_owned()),
            "old child URL must be purged on parent rename: {urls:?}"
        );
        assert!(
            urls.contains(&"https://site/guide-inv/new/intro".to_owned()),
            "new child URL must be purged on parent rename: {urls:?}"
        );
    }

    #[tokio::test]
    async fn move_entries_emits_committed_was_public_and_prior_path_under_race() {
        use vyasa_core::post::hierarchy;
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let guide = create_guide_type(&db).await;

        let sec_a = create_guide_entry(&posts, guide, PostStatus::Published, "a", None).await;
        let sec_b = create_guide_entry(&posts, guide, PostStatus::Published, "b", None).await;
        let sec_c = create_guide_entry(&posts, guide, PostStatus::Published, "c", None).await;
        let intro = create_guide_entry(
            &posts,
            guide,
            PostStatus::Published,
            "intro",
            Some(sec_a.id),
        )
        .await;

        // Lock the tree in tx2, move `intro` from `a` -> `b` inside tx2, while
        // `move_entries` tries to move `intro` to `c` concurrently.
        let mut tx2 = db.pool().begin().await.expect("begin race tx");
        let _: Vec<(i64,)> = sqlx::query_as(
            "SELECT id FROM posts WHERE type = 'guide-inv' AND status <> 'trash' ORDER BY id FOR UPDATE",
        )
        .fetch_all(&mut *tx2)
        .await
        .expect("lock guide rows");
        sqlx::query("UPDATE posts SET parent_id = $2, path = 'b/intro' WHERE id = $1")
            .bind(intro.id)
            .bind(sec_b.id)
            .execute(&mut *tx2)
            .await
            .expect("concurrent move a -> b");

        let mut rx = events::subscribe();
        let posts_bg = posts.clone();
        let guide_bg = guide;
        let target_c = sec_c.id;
        let intro_id = intro.id;
        let move_task = tokio::spawn(async move {
            posts_bg
                .move_entries(
                    guide_bg,
                    &[hierarchy::Move {
                        id: intro_id,
                        parent_id: Some(target_c),
                        position: 0,
                    }],
                )
                .await
        });

        let mut locked = false;
        for _ in 0..40 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND pid <> pg_backend_pid()
                   AND wait_event_type = 'Lock'
                   AND query LIKE '%FROM posts%WHERE type = $1 AND status <> %FOR UPDATE%'",
            )
            .fetch_one(db.pool())
            .await
            .expect("check lock wait");
            if waiting > 0 {
                locked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(locked, "move_entries should block on tx2 tree lock");

        tx2.commit().await.expect("commit a -> b move");
        move_task
            .await
            .expect("join move_entries")
            .expect("move_entries replans and succeeds");

        let intro_ev = next_post_event(&mut rx, intro.id).await;
        assert_eq!(
            intro_ev,
            events::Event::Updated(events::PostUpdated {
                post_id: intro.id,
                was_public: true,
                prior_public_path: Some("b/intro".to_owned()),
                listing_changed: true,
            })
        );
    }

    #[tokio::test]
    async fn purge_edge_batch_coalesces_listing_discovery_on_parent_rename() {
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let pool = db.pool().clone();
        let guide = vyasa_db::content_models::PostType::register("guide-coalesce").unwrap();
        vyasa_db::content_models::PostType::set_traits("guide-coalesce", true, None).unwrap();

        let parent = create_guide_entry(&posts, guide, PostStatus::Published, "docs", None).await;
        let mut children = Vec::new();
        for i in 1..=5 {
            children.push(
                create_guide_entry(
                    &posts,
                    guide,
                    PostStatus::Published,
                    &format!("c{i}"),
                    Some(parent.id),
                )
                .await,
            );
        }

        let themes = vyasa_db::repo::themes::ThemesRepo::new(pool);
        let bundle = crate::public::routes::BundleCache::default();
        let plugin_surface = Arc::new(crate::plugin_surface::PluginSurface::default());
        let cards = crate::social_card::SocialCards::new(1 << 20);
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        let rec = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = rec.clone();

        let mut events = vec![events::Event::Updated(events::PostUpdated {
            post_id: parent.id,
            was_public: true,
            prior_public_path: Some("old-docs".to_owned()),
            listing_changed: true,
        })];
        for (idx, child) in children.iter().enumerate() {
            events.push(events::Event::Updated(events::PostUpdated {
                post_id: child.id,
                was_public: true,
                prior_public_path: Some(format!("old-docs/c{}", idx + 1)),
                listing_changed: true,
            }));
        }
        let batch: Vec<(&events::Event, Vec<vyasa_db::content_models::PostRow>)> =
            events.iter().map(|e| (e, Vec::new())).collect();

        let discover_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&discover_calls);
        purge_edge_batch_with_discovery(
            &purger,
            &posts,
            &cards,
            &batch,
            Some("https://example.test"),
            &pattern,
            || async {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                discover_listing_pages(&posts, &themes, &bundle, &plugin_surface, false).await
            },
        )
        .await;

        assert_eq!(
            discover_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "parent + 5 descendant updates in one batch must run listing discovery once"
        );
        let urls = rec.urls.lock().unwrap();
        assert!(
            urls.contains(&"https://example.test/blog".to_owned()),
            "{urls:?}"
        );
        assert!(
            urls.contains(&"https://example.test/library".to_owned()),
            "{urls:?}"
        );
        assert!(urls.contains(&"https://example.test/guide-coalesce/docs".to_owned()));
        assert!(urls.contains(&"https://example.test/guide-coalesce/old-docs".to_owned()));
        assert!(urls.contains(&"https://example.test/guide-coalesce/docs/c5".to_owned()));
        assert!(urls.contains(&"https://example.test/guide-coalesce/old-docs/c5".to_owned()));
    }

    #[tokio::test]
    async fn purge_edge_across_batches_runs_listing_discovery_once_and_purges_all_children() {
        use vyasa_db::content_models::PostStatus;

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let pool = db.pool().clone();
        let guide = vyasa_db::content_models::PostType::register("guide-multibatch").unwrap();
        vyasa_db::content_models::PostType::set_traits("guide-multibatch", true, None).unwrap();

        let parent = create_guide_entry(&posts, guide, PostStatus::Published, "docs", None).await;
        let mut children = Vec::new();
        for i in 1..=5 {
            children.push(
                create_guide_entry(
                    &posts,
                    guide,
                    PostStatus::Published,
                    &format!("c{i}"),
                    Some(parent.id),
                )
                .await,
            );
        }

        let themes = vyasa_db::repo::themes::ThemesRepo::new(pool);
        let bundle = crate::public::routes::BundleCache::default();
        let plugin_surface = Arc::new(crate::plugin_surface::PluginSurface::default());
        let cards = crate::social_card::SocialCards::new(1 << 20);
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        let rec = Arc::new(Recording::default());
        let purger: Arc<dyn Purger> = rec.clone();

        let parent_ev = events::Event::Updated(events::PostUpdated {
            post_id: parent.id,
            was_public: true,
            prior_public_path: Some("old-docs".to_owned()),
            listing_changed: true,
        });
        let child_evs: Vec<events::Event> = children
            .iter()
            .enumerate()
            .map(|(idx, child)| {
                events::Event::Updated(events::PostUpdated {
                    post_id: child.id,
                    was_public: true,
                    prior_public_path: Some(format!("old-docs/c{}", idx + 1)),
                    listing_changed: false,
                })
            })
            .collect();

        // Split the single parent rename across three invalidator batches sharing
        // one discovery counter.
        let batch1: Vec<(&events::Event, Vec<vyasa_db::content_models::PostRow>)> =
            vec![(&parent_ev, Vec::new()), (&child_evs[0], Vec::new())];
        let batch2: Vec<(&events::Event, Vec<vyasa_db::content_models::PostRow>)> =
            vec![(&child_evs[1], Vec::new()), (&child_evs[2], Vec::new())];
        let batch3: Vec<(&events::Event, Vec<vyasa_db::content_models::PostRow>)> =
            vec![(&child_evs[3], Vec::new()), (&child_evs[4], Vec::new())];

        let discover_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for batch in [&batch1, &batch2, &batch3] {
            let counter = Arc::clone(&discover_calls);
            purge_edge_batch_with_discovery(
                &purger,
                &posts,
                &cards,
                batch,
                Some("https://example.test"),
                &pattern,
                || async {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    discover_listing_pages(&posts, &themes, &bundle, &plugin_surface, false).await
                },
            )
            .await;
        }

        assert_eq!(
            discover_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "descendant events with listing_changed=false must not re-run listing discovery in later batches"
        );
        let urls = rec.urls.lock().unwrap();
        assert!(urls.contains(&"https://example.test/blog".to_owned()));
        assert!(urls.contains(&"https://example.test/guide-multibatch/docs".to_owned()));
        assert!(urls.contains(&"https://example.test/guide-multibatch/old-docs".to_owned()));
        for i in 1..=5 {
            assert!(
                urls.contains(&format!("https://example.test/guide-multibatch/docs/c{i}")),
                "missing new URL for c{i}: {urls:?}"
            );
            assert!(
                urls.contains(&format!(
                    "https://example.test/guide-multibatch/old-docs/c{i}"
                )),
                "missing prior URL for c{i}: {urls:?}"
            );
        }
    }

    #[tokio::test]
    async fn withdrawn_social_card_purges_apart_from_batch_and_keeps_tracking_on_failure() {
        #[derive(Default)]
        struct CallRecorder {
            succeed: std::sync::atomic::AtomicBool,
            batches: std::sync::Mutex<Vec<Vec<String>>>,
        }

        impl Purger for CallRecorder {
            fn purge<'a>(
                &'a self,
                urls: Vec<String>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
            {
                self.batches.lock().unwrap().push(urls);
                let ok = self.succeed.load(std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move { ok })
            }

            fn purge_all<'a>(
                &'a self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
            {
                Box::pin(async { true })
            }
        }

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let withdrawn = create_test_post(
            &posts,
            vyasa_db::content_models::PostStatus::Published,
            "withdrawn-card-post",
        )
        .await;
        let other = create_test_post(
            &posts,
            vyasa_db::content_models::PostStatus::Published,
            "unrelated-live-post",
        )
        .await;
        posts.trash(withdrawn.id).await.unwrap();

        let cards = crate::social_card::SocialCards::new(1 << 20);
        cards.record_served_for_test(withdrawn.id, "post", "abcdef0123456789");
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );
        let rec = Arc::new(CallRecorder::default());
        let purger: Arc<dyn Purger> = rec.clone();

        let trashed_ev = events::Event::Trashed(events::PostTrashed {
            post_id: withdrawn.id,
            was_public: true,
            prior_public_path: Some("withdrawn-card-post".into()),
        });
        let pub_ev = events::Event::Published(events::PostPublished {
            post_id: other.id,
            author_id: 9801,
        });
        let batch = vec![(&pub_ev, Vec::new()), (&trashed_ev, Vec::new())];

        // First attempt fails: withdrawal card went in its own call and remains tracked.
        purge_edge_batch_with_discovery(
            &purger,
            &posts,
            &cards,
            &batch,
            Some("https://example.test"),
            &pattern,
            || async { Ok(ListingDiscovery::Entries(Vec::new())) },
        )
        .await;
        {
            let batches = rec.batches.lock().unwrap();
            assert_eq!(batches.len(), 2, "{batches:?}");
            let expected_card = format!(
                "https://example.test/_card/{}-abcdef0123456789.png",
                withdrawn.id
            );
            assert_eq!(batches[0], vec![expected_card.clone()]);
            assert!(
                !batches[1].contains(&expected_card),
                "combined batch must not mix withdrawn card URL: {:?}",
                batches[1]
            );
        }
        assert_eq!(
            cards
                .peek_urls(withdrawn.id, vyasa_db::content_models::PostType::Post)
                .len(),
            1,
            "card tracking must survive failed edge purge"
        );

        // Retry succeeds: card tracking is now removed.
        rec.succeed.store(true, std::sync::atomic::Ordering::SeqCst);
        purge_edge_batch_with_discovery(
            &purger,
            &posts,
            &cards,
            &[(&trashed_ev, Vec::new())],
            Some("https://example.test"),
            &pattern,
            || async { Ok(ListingDiscovery::Entries(Vec::new())) },
        )
        .await;
        assert!(cards
            .take_urls(withdrawn.id, vyasa_db::content_models::PostType::Post)
            .is_empty());
    }

    #[tokio::test]
    async fn hard_delete_missing_row_sends_zone_purge_immediately_before_targeted_chunks() {
        #[derive(Default)]
        struct OrderRecorder {
            log: std::sync::Mutex<Vec<&'static str>>,
        }

        impl Purger for OrderRecorder {
            fn purge<'a>(
                &'a self,
                _urls: Vec<String>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
            {
                self.log.lock().unwrap().push("purge");
                Box::pin(async { true })
            }

            fn purge_all<'a>(
                &'a self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
            {
                self.log.lock().unwrap().push("purge_all");
                Box::pin(async { true })
            }
        }

        let db = vyasa_testkit::TestDb::new().await;
        let posts = seed_listing_fixture(&db).await;
        let live = create_test_post(
            &posts,
            vyasa_db::content_models::PostStatus::Published,
            "live-post",
        )
        .await;

        let rec = Arc::new(OrderRecorder::default());
        let purger: Arc<dyn Purger> = rec.clone();
        let cards = crate::social_card::SocialCards::new(1 << 20);
        cards.record_served_for_test(999_999, "post", "fedcba9876543210");
        let pattern = vyasa_core::options::PermalinkPattern(
            vyasa_core::options::PermalinkPattern::DEFAULT.into(),
        );

        let del_ev = events::Event::Deleted(events::PostDeleted { post_id: 999_999 });
        let pub_ev = events::Event::Published(events::PostPublished {
            post_id: live.id,
            author_id: 9801,
        });
        let batch = vec![(&del_ev, Vec::new()), (&pub_ev, Vec::new())];
        purge_edge_batch_with_discovery(
            &purger,
            &posts,
            &cards,
            &batch,
            Some("https://example.test"),
            &pattern,
            || async {
                rec.log.lock().unwrap().push("discover");
                Ok(ListingDiscovery::Entries(Vec::new()))
            },
        )
        .await;

        assert_eq!(
            *rec.log.lock().unwrap(),
            vec!["purge_all", "discover", "purge"]
        );
        assert!(cards
            .take_urls(999_999, vyasa_db::content_models::PostType::Post)
            .is_empty());
    }
}
