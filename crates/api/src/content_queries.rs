//! The api-side implementation of the themes `ContentQueries` seam.
//!
//! Wraps repositories/services into the trait the dynamic-block resolvers
//! consume; this is also the point where plugin hook filtering will be
//! injected (phase 33).

use vyasa_common::AppError;
use vyasa_db::content_models::Taxonomy;
use vyasa_db::content_models::{PostStatus, PostType};
use vyasa_db::repo::{CommentsRepo, PostsRepo, TermsRepo};
use vyasa_themes::{CommentNodeData, ContentQueries, MonthArchiveData, PostCardData, TermLinkData};

use std::collections::BTreeMap;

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

/// The most nodes a published tree (a docs sidebar's `context.tree`) holds.
/// The docs plugin imports up to 5000 pages, so the tree holds as many.
const MAX_TREE_NODES: usize = 5000;

/// Concrete query facade.
pub struct ApiContentQueries {
    posts: PostsRepo,
    terms: TermsRepo,
    comments: CommentsRepo,
    menus: vyasa_db::repo::MenusRepo,
    /// Embeddings and recordings for the AI-backed blocks.
    ai_data: vyasa_db::repo::AiDataRepo,
    /// Feature switches.
    options: vyasa_db::repo::OptionsRepo,
    /// Which custom types are currently served. A binding to a type whose
    /// plugin is disabled resolves to nothing, matching the router: the
    /// rows survive, they just stop being shown.
    plugin_surface: std::sync::Arc<crate::plugin_surface::PluginSurface>,
    /// Administrators' content types and field definitions.
    pool: sqlx::PgPool,
    /// Published trees of hierarchical types, kept for a few seconds so a
    /// page with several tree-aware sections reads each tree once.
    trees: BuildOnceCache<std::sync::Arc<Vec<vyasa_themes::TreeNodeData>>>,
}

impl std::fmt::Debug for ApiContentQueries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiContentQueries")
    }
}

/// A short-lived cache whose misses build once: requests that miss
/// together queue on one gate and all but the first find its value, so a
/// cache expiry under load costs one build, not one per request.
///
/// A build that overlaps [`BuildOnceCache::forget`] is returned to its
/// caller but not stored: it may have read the data before the change that
/// caused the invalidation, and storing it would hand that stale value to
/// every request queued behind it.
pub(crate) struct BuildOnceCache<V> {
    cache: moka::sync::Cache<String, V>,
    gate: tokio::sync::Mutex<()>,
    /// Bumped by every [`BuildOnceCache::forget`].
    generation: std::sync::atomic::AtomicU64,
}

impl<V: Clone + Send + Sync + 'static> BuildOnceCache<V> {
    pub(crate) fn new(cache: moka::sync::Cache<String, V>) -> Self {
        Self {
            cache,
            gate: tokio::sync::Mutex::new(()),
            generation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Drops every value, and keeps any build already running from storing
    /// its result.
    pub(crate) fn forget(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.cache.invalidate_all();
    }

    /// The value cached under `key`, or the one `build` returns (stored
    /// unless [`Self::forget`] ran while it was built). A failed build is
    /// not stored.
    pub(crate) async fn get_or_build<F, Fut>(&self, key: &str, build: F) -> Result<V, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<V, String>>,
    {
        if let Some(hit) = self.cache.get(key) {
            return Ok(hit);
        }
        let _building = self.gate.lock().await;
        if let Some(hit) = self.cache.get(key) {
            return Ok(hit);
        }
        let generation = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        let value = build().await?;
        if self.generation.load(std::sync::atomic::Ordering::SeqCst) == generation {
            self.cache.insert(key.to_owned(), value.clone());
            // The check above and the insert are two steps, so a `forget`
            // can land between them, after its `invalidate_all` already ran.
            // Insert, then re-check: if the generation moved, drop what was
            // stored. A bump after this re-read is followed by its own
            // `invalidate_all`, which post-dates the insert and drops it.
            if self.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                self.cache.invalidate(key);
            }
        }
        Ok(value)
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }
}

fn clean_excerpt(raw: Option<&str>) -> String {
    raw.map(|e| crate::public::page_meta::plain_text(e.trim()))
        .unwrap_or_default()
}

impl ApiContentQueries {
    /// Builds the facade from repos already present in [`crate::state::AppState`].
    #[must_use]
    #[allow(clippy::too_many_arguments)] // one per repository it reads
    pub fn new(
        posts: PostsRepo,
        terms: TermsRepo,
        comments: CommentsRepo,
        menus: vyasa_db::repo::MenusRepo,
        ai_data: vyasa_db::repo::AiDataRepo,
        options: vyasa_db::repo::OptionsRepo,
        plugin_surface: std::sync::Arc<crate::plugin_surface::PluginSurface>,
        pool: sqlx::PgPool,
    ) -> Self {
        Self {
            posts,
            terms,
            comments,
            menus,
            ai_data,
            options,
            plugin_surface,
            pool,
            trees: BuildOnceCache::new(
                moka::sync::Cache::builder()
                    .max_capacity(64)
                    .time_to_live(std::time::Duration::from_secs(30))
                    .build(),
            ),
        }
    }

    /// The published tree of a hierarchical type a visitor may open, in
    /// reading order, at most [`MAX_TREE_NODES`] entries. Empty for anything else.
    async fn tree_impl(
        &self,
        post_type: &str,
    ) -> Result<std::sync::Arc<Vec<vyasa_themes::TreeNodeData>>, String> {
        let Ok(ty) = PostType::parse(post_type) else {
            return Ok(std::sync::Arc::default());
        };
        if !ty.is_hierarchical()
            || !crate::policy::publicly_openable(&self.plugin_surface, &self.pool, ty).await
        {
            return Ok(std::sync::Arc::default());
        }
        self.trees
            .get_or_build(ty.as_str(), || self.build_tree(ty))
            .await
    }

    /// Reads a hierarchical type's tree from the database (no cache).
    async fn build_tree(
        &self,
        ty: PostType,
    ) -> Result<std::sync::Arc<Vec<vyasa_themes::TreeNodeData>>, String> {
        let rows = self
            .posts
            .published_tree(ty, MAX_TREE_NODES)
            .await
            .map_err(|e| e.to_string())?;
        let (pattern, _, _) = self.presentation().await;
        let defs = vyasa_core::content::ContentFieldsService::new(self.pool.clone())
            .definitions(ty)
            .await
            .unwrap_or_default();
        // Scalars only: a media or entry reference would need resolving
        // (and visibility checks) that a navigation tree never wants.
        let scalar: Vec<_> = defs
            .into_iter()
            .filter(|d| {
                !matches!(
                    d.kind,
                    vyasa_core::content::FieldKind::Media | vyasa_core::content::FieldKind::Entry
                )
            })
            .collect();
        let nodes: Vec<vyasa_themes::TreeNodeData> = rows
            .iter()
            .map(|p| vyasa_themes::TreeNodeData {
                id: p.id,
                parent_id: p.parent_id,
                position: p.position,
                title: p.title.clone(),
                slug: p.slug.clone(),
                url: pattern.path_for(p),
                fields: crate::entry_fields::defined_values(&scalar, &p.meta),
            })
            .collect();
        Ok(std::sync::Arc::new(nodes))
    }

    async fn entry_context_impl(
        &self,
        post_id: i64,
    ) -> Result<Option<vyasa_themes::EntryContextData>, String> {
        let Ok(post) = self.posts.get(post_id).await else {
            return Ok(None);
        };
        if !post.post_type.is_hierarchical()
            || post.status != PostStatus::Published
            || post.password_hash.is_some()
        {
            return Ok(None);
        }
        let tree = self.tree_impl(post.post_type.as_str()).await?;
        let Some(node) = tree.iter().find(|n| n.id == post_id) else {
            return Ok(None);
        };
        let mut ancestors = Vec::new();
        let mut parent = node.parent_id;
        while let Some(id) = parent {
            if ancestors.contains(&id) {
                break;
            }
            ancestors.push(id);
            parent = tree.iter().find(|n| n.id == id).and_then(|n| n.parent_id);
        }
        ancestors.reverse();
        Ok(Some(vyasa_themes::EntryContextData {
            node: node.clone(),
            post_type: post.post_type.as_str().to_owned(),
            ancestors,
        }))
    }

    async fn presentation(&self) -> (vyasa_core::options::PermalinkPattern, chrono_tz::Tz, String) {
        let service = vyasa_core::options::OptionsService::new(self.options.clone());
        let pattern = service.permalink_pattern().await.unwrap_or_else(|_| {
            vyasa_core::options::PermalinkPattern(
                vyasa_core::options::PermalinkPattern::DEFAULT.into(),
            )
        });
        let zone = service
            .string_option("timezone")
            .await
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(chrono_tz::UTC);
        let format = service
            .string_option("date_format")
            .await
            .ok()
            .filter(|s| crate::public::page_meta::valid_date_format(s))
            .unwrap_or_else(|| "%b %e, %Y".into());
        (pattern, zone, format)
    }

    async fn entries_impl(
        &self,
        source: &str,
        sort: vyasa_themes::EntrySort,
        limit: u32,
        offset: u32,
        term: Option<&str>,
    ) -> Result<Vec<PostCardData>, String> {
        let bind = vyasa_themes::Binding {
            source: source.to_owned(),
            term: term.map(str::to_owned),
            sort,
            field_sort: None,
            filters: Vec::new(),
            limit,
            offset,
        };
        self.bound_impl(&bind).await
    }

    async fn bound_impl(&self, bind: &vyasa_themes::Binding) -> Result<Vec<PostCardData>, String> {
        // An unknown type is not an error: a binding survives its plugin
        // (or a deleted content type) the way stored entries do, and
        // renders as an empty section until the type returns. Same for a
        // term that no longer exists.
        let Ok(post_type) = PostType::parse(&bind.source) else {
            return Ok(Vec::new());
        };
        // Only types the public may see: never patterns, and a custom
        // type only while it is served publicly — the router's rule. The
        // interned name outlives its owner (stored rows must stay
        // decodable), so registration alone is not the test.
        if !crate::policy::publicly_openable(&self.plugin_surface, &self.pool, post_type).await {
            return Ok(Vec::new());
        }
        let term_id = match bind.term.as_deref() {
            Some(spec) => {
                let (taxonomy, slug) = match spec.split_once(':') {
                    Some((tax, slug)) => {
                        let Ok(taxonomy) = vyasa_db::content_models::Taxonomy::parse(tax) else {
                            return Ok(Vec::new());
                        };
                        (taxonomy, slug)
                    }
                    None => (vyasa_db::content_models::Taxonomy::Category, spec),
                };
                match self.terms.get_by_slug(taxonomy, slug).await {
                    Ok(term) => Some(term.id),
                    Err(_) => return Ok(Vec::new()),
                }
            }
            None => None,
        };
        let sort = match bind.sort {
            vyasa_themes::EntrySort::Newest => vyasa_db::repo::PostSort::Newest,
            vyasa_themes::EntrySort::Oldest => vyasa_db::repo::PostSort::Oldest,
            vyasa_themes::EntrySort::Title => vyasa_db::repo::PostSort::Title,
            vyasa_themes::EntrySort::Updated => vyasa_db::repo::PostSort::Updated,
        };
        // Field conditions and orders name fields of the type as defined
        // now. A condition on a field that no longer exists matches
        // nothing; an order by one falls back to the plain order. Neither
        // is an error: a page never fails because its binding outlived a
        // field.
        let defined: Vec<String> = if bind.filters.is_empty() && bind.field_sort.is_none() {
            Vec::new()
        } else {
            vyasa_core::content::ContentFieldsService::new(self.pool.clone())
                .definitions(post_type)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|d| d.key)
                .collect()
        };
        if bind.filters.iter().any(|(k, _)| !defined.contains(k)) {
            return Ok(Vec::new());
        }
        let field_sort = bind
            .field_sort
            .as_ref()
            .filter(|o| defined.contains(&o.key))
            .map(|o| (o.key.as_str(), o.descending));
        let rows = self
            .posts
            .list_bound(&vyasa_db::repo::BoundQuery {
                post_type,
                term_id,
                sort,
                field_sort,
                filters: &bind.filters,
                limit: bind.limit.clamp(1, vyasa_themes::MAX_BOUND_ENTRIES),
                offset: bind.offset,
            })
            .await
            .map_err(|e| e.to_string())?;
        let (pattern, zone, date_format) = self.presentation().await;
        let mut cards: Vec<PostCardData> = rows
            .into_iter()
            .map(|p| PostCardData {
                id: p.id,
                title: p.title.clone(),
                url: pattern.path_for(&p),
                excerpt: clean_excerpt(p.excerpt.as_deref()),
                thumb_url: p
                    .meta
                    .get("featured_media_url")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                blurhash: p
                    .meta
                    .get("featured_blurhash")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                thumb_width: None,
                thumb_height: None,
                thumb_srcset: String::new(),
                thumb_focal: p
                    .meta
                    .get("featured_focal")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                date: p.published_at.map_or_else(String::new, |d| {
                    d.with_timezone(&zone).format(&date_format).to_string()
                }),
                author: String::new(), // author join deferred to phase 40 cards
            })
            .collect();
        self.fill_thumb_sizes(&mut cards).await;
        Ok(cards)
    }

    /// The size and `srcset` of each card picture the media library
    /// serves, in one query for the list, so a card reserves its space
    /// before the picture arrives and offers only renditions that exist.
    /// A picture from elsewhere, or a lookup that fails, leaves the size
    /// unknown and the card as it was.
    async fn fill_thumb_sizes(&self, cards: &mut [PostCardData]) {
        let wanted: Vec<(usize, i64, Option<String>)> = cards
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let (id, variant) = media_url_parts(c.thumb_url.as_deref()?)?;
                Some((i, id, variant))
            })
            .collect();
        if wanted.is_empty() {
            return;
        }
        let mut ids: Vec<i64> = wanted.iter().map(|(_, id, _)| *id).collect();
        ids.sort_unstable();
        ids.dedup();
        let Ok(rows) = vyasa_db::repo::MediaRepo::new(self.pool.clone())
            .get_many_live(&ids)
            .await
        else {
            return;
        };
        let by_id: std::collections::HashMap<i64, vyasa_db::content_models::MediaRow> =
            rows.into_iter().map(|m| (m.id, m)).collect();
        for (i, id, variant) in wanted {
            if let (Some(m), Some(card)) = (by_id.get(&id), cards.get_mut(i)) {
                (card.thumb_width, card.thumb_height) = picture_size(m, variant.as_deref());
                card.thumb_srcset = crate::public::routes::card_srcset(m);
            }
        }
    }
}

/// The media id and rendition in `/api/v1/media/{id}/raw[?variant=name]`.
fn media_url_parts(url: &str) -> Option<(i64, Option<String>)> {
    let (id, tail) = url.strip_prefix("/api/v1/media/")?.split_once("/raw")?;
    let id = id.parse().ok()?;
    if tail.is_empty() {
        return Some((id, None));
    }
    let name = tail.strip_prefix("?variant=")?;
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then(|| (id, Some(name.to_owned())))
}

/// The pixel size of what `/raw?variant=name` serves: the rendition when
/// the upload has it (same aspect ratio, its own width), the original
/// otherwise, which is what the endpoint falls back to.
fn picture_size(
    m: &vyasa_db::content_models::MediaRow,
    variant: Option<&str>,
) -> (Option<u32>, Option<u32>) {
    let positive = |v: Option<i32>| v.and_then(|v| u32::try_from(v).ok()).filter(|v| *v > 0);
    let (width, height) = (positive(m.width), positive(m.height));
    let rendition = variant
        .and_then(|name| m.derivatives.get(name))
        .and_then(|d| d.get("width"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|w| u32::try_from(w).ok())
        .filter(|w| *w > 0);
    match rendition {
        Some(rw) => {
            let rh = width.zip(height).and_then(|(w, h)| {
                u32::try_from((u64::from(h) * u64::from(rw) + u64::from(w) / 2) / u64::from(w)).ok()
            });
            (Some(rw), rh)
        }
        None => (width, height),
    }
}

#[cfg(test)]
mod thumb_size_tests {
    use super::media_url_parts;

    #[test]
    fn a_media_library_url_names_its_item_and_rendition() {
        assert_eq!(media_url_parts("/api/v1/media/42/raw"), Some((42, None)));
        assert_eq!(
            media_url_parts("/api/v1/media/42/raw?variant=medium"),
            Some((42, Some("medium".to_owned())))
        );
        for other in [
            "https://cdn.example.com/a.jpg",
            "/api/v1/media/x/raw",
            "/api/v1/media/42/rawx",
            "/api/v1/media/42/raw?variant=a&b=c",
        ] {
            assert_eq!(media_url_parts(other), None, "{other}");
        }
    }
}

fn build_page_tree(
    parent: Option<i64>,
    depth: u8,
    by_parent: &std::collections::BTreeMap<Option<i64>, Vec<vyasa_db::content_models::PostRow>>,
    out: &mut Vec<vyasa_themes::PageNodeData>,
) {
    if depth > 3 {
        return;
    }
    for p in by_parent.get(&parent).into_iter().flatten() {
        out.push(vyasa_themes::PageNodeData {
            id: p.id,
            title: p.title.clone(),
            url: format!("/{}", p.slug),
            depth,
        });
        build_page_tree(Some(p.id), depth + 1, by_parent, out);
    }
}

impl ContentQueries for ApiContentQueries {
    fn entries<'a>(
        &'a self,
        source: &'a str,
        sort: vyasa_themes::EntrySort,
        limit: u32,
        term: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<PostCardData>, String>> + Send + 'a>,
    > {
        Box::pin(self.entries_impl(source, sort, limit, 0, term))
    }

    fn entries_page<'a>(
        &'a self,
        source: &'a str,
        sort: vyasa_themes::EntrySort,
        limit: u32,
        offset: u32,
        term: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<PostCardData>, String>> + Send + 'a>,
    > {
        Box::pin(self.entries_impl(source, sort, limit, offset, term))
    }

    fn bound_entries<'a>(
        &'a self,
        bind: &'a vyasa_themes::Binding,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<PostCardData>, String>> + Send + 'a>,
    > {
        Box::pin(self.bound_impl(bind))
    }

    fn categories<'a>(
        &'a self,
        show_counts: bool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<TermLinkData>, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let rows = self
                .terms
                .list(Some(Taxonomy::Category), true)
                .await
                .unwrap_or_default();
            Ok(rows
                .into_iter()
                .map(|wc| TermLinkData {
                    name: wc.term.name,
                    url: format!("/category/{}", wc.term.slug),
                    count: if show_counts {
                        Some(wc.post_count)
                    } else {
                        None
                    },
                })
                .collect())
        })
    }

    fn popular_tags<'a>(
        &'a self,
        count: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<TermLinkData>, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let rows = self
                .terms
                .list(Some(Taxonomy::Tag), true)
                .await
                .unwrap_or_default();
            let mut links: Vec<TermLinkData> = rows
                .into_iter()
                .map(|wc| TermLinkData {
                    name: wc.term.name,
                    url: format!("/tag/{}", wc.term.slug),
                    count: Some(wc.post_count),
                })
                .collect();
            links.sort_by_key(|l| std::cmp::Reverse(l.count));
            links.truncate(count as usize);
            Ok(links)
        })
    }

    fn monthly_archives<'a>(
        &'a self,
        months: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<MonthArchiveData>, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let raw = self
                .posts
                .month_counts(months)
                .await
                .map_err(|e: AppError| e.to_string())?;
            Ok(raw
                .into_iter()
                .map(|(year, month, count)| MonthArchiveData {
                    label: format!("{} {year}", MONTH_NAMES[(month as usize - 1).min(11)]),
                    url: format!("/archive/{year}/{month:02}"),
                    count,
                })
                .collect())
        })
    }

    fn navigation_menu<'a>(
        &'a self,
        slug: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
    {
        Box::pin(async move {
            let menu = self.menus.get_by_slug(slug).await;
            match menu {
                Ok(menu) => {
                    let items = self.menus.items(menu.id).await.map_err(|e| e.to_string())?;
                    Ok(vyasa_core::menu::MenuDraft::from_rows(&menu, &items).render_html())
                }
                Err(AppError::NotFound { .. }) => Ok(String::new()),
                Err(e) => Err(e.to_string()),
            }
        })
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
        Box::pin(async move {
            // Pages with parent ordering from the posts table.
            let filter = vyasa_db::repo::PostFilter {
                status: Some(PostStatus::Published),
                post_type: Some(vyasa_db::content_models::PostType::Page),
                limit: 200,
                ..vyasa_db::repo::PostFilter::default()
            };
            let rows = self.posts.list(&filter).await.map_err(|e| e.to_string())?;
            let mut by_parent: std::collections::BTreeMap<Option<i64>, Vec<_>> =
                std::collections::BTreeMap::new();
            for p in &rows {
                by_parent
                    .entry(p.parent_id)
                    .or_insert_with(Vec::new)
                    .push(vyasa_db::content_models::PostRow::clone(p));
            }
            let mut out = Vec::new();
            build_page_tree(None, 1, &by_parent, &mut out);
            Ok(out)
        })
    }

    fn tree<'a>(
        &'a self,
        post_type: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<vyasa_themes::TreeNodeData>, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move { Ok(self.tree_impl(post_type).await?.as_ref().clone()) })
    }

    fn entry_context<'a>(
        &'a self,
        post_id: i64,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<vyasa_themes::EntryContextData>, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(self.entry_context_impl(post_id))
    }

    fn forget_trees(&self) {
        self.trees.forget();
    }

    fn related_posts<'a>(
        &'a self,
        post_id: i64,
        count: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<PostCardData>, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let on = self
                .options
                .get_or_default("ai_related_posts", serde_json::Value::Bool(false))
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !on {
                return Ok(Vec::new());
            }
            let limit = usize::try_from(count.clamp(1, 10)).unwrap_or(5);
            // Only entries the public may open: no protected entry, no
            // block, no type that is not served publicly.
            let public_custom =
                crate::policy::PublicTypes::load(&self.plugin_surface, &self.pool).await;
            let slugs: Vec<String> = public_custom.slugs();
            let ids = crate::ai_features::related_ids(&self.ai_data, post_id, limit, &slugs)
                .await
                .map_err(|e| e.to_string())?;
            let (pattern, zone, date_format) = self.presentation().await;
            let mut cards = Vec::with_capacity(ids.len());
            for id in ids {
                if let Ok(p) = self.posts.get(id).await {
                    if p.status == PostStatus::Published
                        && p.password_hash.is_none()
                        && public_custom.opens(p.post_type)
                    {
                        cards.push(PostCardData {
                            id: p.id,
                            title: p.title.clone(),
                            url: pattern.path_for(&p),
                            excerpt: clean_excerpt(p.excerpt.as_deref()),
                            thumb_url: None,
                            thumb_focal: None,
                            blurhash: None,
                            thumb_width: None,
                            thumb_height: None,
                            thumb_srcset: String::new(),
                            date: p.published_at.map_or_else(String::new, |d| {
                                d.with_timezone(&zone).format(&date_format).to_string()
                            }),
                            author: String::new(),
                        });
                    }
                }
            }
            Ok(cards)
        })
    }

    fn post_audio_url<'a>(
        &'a self,
        post_id: i64,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<String>, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let row = self
                .ai_data
                .post_audio(post_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok(row.map(|a| format!("/api/v1/media/{}/raw", a.media_id)))
        })
    }

    fn approved_comments<'a>(
        &'a self,
        post_id: i64,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<CommentNodeData>, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let rows = self
                .comments
                .list_approved_threaded(post_id)
                .await
                .map_err(|e| e.to_string())?;
            let (_, zone, date_format) = self.presentation().await;
            Ok(thread_from_rows(&rows, zone, &date_format))
        })
    }
}

fn build_children(
    parent: Option<i64>,
    children: &BTreeMap<Option<i64>, Vec<i64>>,
    by_id: &BTreeMap<i64, vyasa_db::content_models::CommentRow>,
    zone: chrono_tz::Tz,
    date_format: &str,
) -> Vec<CommentNodeData> {
    children
        .get(&parent)
        .map(|ids| {
            ids.iter()
                .filter_map(|id| by_id.get(id))
                .map(|c| CommentNodeData {
                    id: c.id,
                    author: c.author_name.clone(),
                    date: c
                        .created_at
                        .with_timezone(&zone)
                        .format(date_format)
                        .to_string(),
                    html: vyasa_themes::sanitize_comment_html(&c.content),
                    children: build_children(Some(c.id), children, by_id, zone, date_format),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn thread_from_rows(
    rows: &[vyasa_db::content_models::CommentRow],
    zone: chrono_tz::Tz,
    date_format: &str,
) -> Vec<CommentNodeData> {
    // Rows arrive depth-first with parent links; rebuild the nested tree.
    let by_id: BTreeMap<i64, vyasa_db::content_models::CommentRow> =
        rows.iter().map(|c| (c.id, c.clone())).collect();
    let mut children: BTreeMap<Option<i64>, Vec<i64>> = BTreeMap::new();
    for c in rows {
        children.entry(c.parent_id).or_default().push(c.id);
    }
    build_children(None, &children, &by_id, zone, date_format)
}

#[cfg(test)]
mod tests {
    use super::BuildOnceCache;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn cache() -> BuildOnceCache<usize> {
        BuildOnceCache::new(moka::sync::Cache::new(4))
    }

    #[tokio::test]
    async fn concurrent_misses_build_once() {
        let trees = cache();
        let builds = AtomicUsize::new(0);
        let counter = &builds;
        let build = move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok::<_, String>(7)
        };
        let got =
            futures::future::join_all((0..8).map(|_| trees.get_or_build("docs", build))).await;
        assert!(got.iter().all(|v| v == &Ok(7)));
        assert_eq!(builds.load(Ordering::SeqCst), 1, "one build for 8 misses");
        assert_eq!(trees.cache.get("docs"), Some(7));
    }

    #[tokio::test]
    async fn a_failed_build_is_not_cached() {
        let trees = cache();
        let failed = trees
            .get_or_build("docs", || async { Err::<usize, _>("down".to_owned()) })
            .await;
        assert_eq!(failed, Err("down".to_owned()));
        assert_eq!(trees.cache.get("docs"), None);
        let ok = trees
            .get_or_build("docs", || async { Ok::<_, String>(1) })
            .await;
        assert_eq!(ok, Ok(1));
    }

    #[tokio::test]
    async fn a_build_overlapping_forget_is_returned_but_not_stored() {
        let trees = cache();
        let stale = trees
            .get_or_build("docs", || async {
                // An editor's change lands while the old tree is read.
                trees.forget();
                Ok::<_, String>(1)
            })
            .await;
        assert_eq!(stale, Ok(1), "the caller still gets its value");
        assert_eq!(trees.cache.get("docs"), None, "but nobody else does");
        let fresh = trees
            .get_or_build("docs", || async { Ok::<_, String>(2) })
            .await;
        assert_eq!(fresh, Ok(2), "the next request builds again");
        assert_eq!(trees.cache.get("docs"), Some(2));
    }

    #[tokio::test]
    async fn waiters_behind_an_overlapped_build_build_fresh() {
        let trees = cache();
        let builds = AtomicUsize::new(0);
        let (trees_ref, counter) = (&trees, &builds);
        let build = move || async move {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            if n == 0 {
                trees_ref.forget();
            }
            Ok::<_, String>(n)
        };
        let got =
            futures::future::join_all((0..4).map(|_| trees.get_or_build("docs", build))).await;
        assert_eq!(got[0], Ok(0), "the first caller gets its own build");
        assert!(got[1..].iter().all(|v| v == &Ok(1)), "{got:?}");
        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "one stale build, one fresh"
        );
    }

    #[test]
    fn clean_excerpt_preserves_literal_angle_brackets_and_strips_tags() {
        use super::clean_excerpt;

        assert_eq!(clean_excerpt(Some("latency < 5 ms")), "latency < 5 ms");
        assert_eq!(clean_excerpt(Some("a < b, 1<2, <")), "a < b, 1<2, <");
        assert_eq!(
            clean_excerpt(Some(
                "Use <code>x</code> and <a href=\"/docs\" title=\"a > b\">link</a>"
            )),
            "Use x and link"
        );
    }
}
