//! Keeps the Tantivy index in step with the post lifecycle.
//!
//! The search crate has always had an index, a query pipeline and an event
//! handler; nothing ever ran them. `/search` fell back to a SQL `LIKE`, and
//! the index stayed empty however many posts were published.
//!
//! This module supplies the missing piece: a task that subscribes to the
//! domain event bus and applies each post event to the index, plus a
//! one-shot rebuild for populating it from the database.
//!
//! Tantivy allows one writer, and the index lives on local disk, so each
//! instance keeps its **own** copy — a local materialised view of the
//! posts table rather than shared state. That is what makes it work across
//! instances: the event bridge relays a publish to every instance, and
//! each applies it to its own index. What a second instance cannot get
//! from the bus is everything that happened before it booted, which is
//! what [`converge_on_boot`] is for.
//!
//! A timed block changes what an entry shows with no event at all. Only the
//! words a page shows now are indexed, and the task reindexes the entry at
//! the moment such a block opens or closes.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use vyasa_core::events::{self, Event};
use vyasa_db::content_models::{PostRow, PostStatus};
use vyasa_db::repo::posts::PostFilter;
use vyasa_search::index::{IndexManager, SearchDoc};

use crate::state::AppState;

/// Only published posts belong in the index — search must not leak drafts,
/// scheduled posts or private ones.
fn is_publicly_searchable(row: &PostRow) -> bool {
    row.status == PostStatus::Published && row.password_hash.is_none() && !asks_noindex(&row.meta)
}

/// An entry that asks search engines to skip it (`seo_noindex`) is kept out
/// of the site's own search too: a hidden documentation page, for one.
pub(crate) fn asks_noindex(meta: &serde_json::Value) -> bool {
    meta.get("seo_noindex").and_then(serde_json::Value::as_bool) == Some(true)
}

/// Whether entries of this type belong in public search at all.
///
/// Reusable patterns have no public URL, and a plugin type that is not
/// currently served publicly would put results in front of visitors that
/// lead nowhere (or worse, surface a type its plugin declared private).
/// `served_custom` is the live set of publicly-served plugin type slugs.
fn type_is_searchable(
    post_type: vyasa_db::content_models::PostType,
    served_custom: &std::collections::HashSet<String>,
) -> bool {
    use vyasa_db::content_models::PostType;
    match post_type {
        PostType::Post | PostType::Page => true,
        PostType::Block => false,
        PostType::Custom(slug) => served_custom.contains(slug),
    }
}

/// Builds the indexable document for a post, or `None` when the post should
/// not be searchable. Returning `None` makes the pipeline delete it, so a
/// post that is unpublished drops out of results.
///
/// `fields` are the entry's non-empty text field values: indexed with the
/// body, so an entry is found by what its fields say. The index schema
/// does not change when fields do — values ride in the body text.
fn doc_for(
    row: &PostRow,
    served_custom: &std::collections::HashSet<String>,
    fields: &[(String, String)],
    terms: Vec<String>,
) -> Option<SearchDoc> {
    if !is_publicly_searchable(row) || !type_is_searchable(row.post_type, served_custom) {
        return None;
    }
    let blocks = blocks_of(row);
    Some(SearchDoc {
        id: u64::try_from(row.id).unwrap_or_default(),
        post_type: row.post_type.as_str().to_owned(),
        slug: row.slug.clone(),
        title: row.title.clone(),
        // Reuses the AI crate's extractor so indexed text matches what a
        // reader actually sees, rather than raw block JSON.
        body: {
            let shown = vyasa_themes::blocks_open_now(&blocks);
            let mut body = vyasa_ai::assist::extract_search_text(&shown, 100_000);
            for (_, value) in fields {
                body.push('\n');
                body.push_str(value);
            }
            body
        },
        terms,
    })
}

/// A post whose body will not parse still deserves to be findable by title,
/// so it has no blocks rather than no place in the index.
fn blocks_of(row: &PostRow) -> Vec<vyasa_core::Block> {
    vyasa_core::block::doc::BlockDocument::from_json(row.content.clone())
        .map(|d| d.blocks)
        .unwrap_or_default()
}

/// The terms an entry is filed under, as `taxonomy:slug` (what a scoped
/// search matches exactly). One small query per entry, on the indexing
/// path only.
pub async fn terms_for(pool: &sqlx::PgPool, post_id: i64) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT t.taxonomy || ':' || t.slug FROM term_relationships r
         JOIN terms t ON t.id = r.term_id WHERE r.post_id = $1 ORDER BY 1",
    )
    .bind(post_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// How many entries the index should hold right now: published, not
/// password-protected, not marked `seo_noindex`, of a type that is publicly
/// searchable — the same predicate `doc_for` applies, so a protected post or a private type does
/// not make the index look behind forever.
///
/// # Errors
/// Propagates the repository error.
pub async fn searchable_count(state: &AppState) -> Result<i64, vyasa_common::AppError> {
    let served = served_custom_types(state).await;
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM posts
         WHERE status = 'published' AND password_hash IS NULL
           AND (type IN ('post', 'page') OR type = ANY($1))
           AND (meta -> 'seo_noindex') IS DISTINCT FROM 'true'::jsonb",
    )
    .bind(served.into_iter().collect::<Vec<String>>())
    .fetch_one(&state.pool)
    .await
    .map_err(|e| vyasa_common::AppError::db(format!("searchable entry count failed: {e}")))
}

/// The custom post types (plugins' and administrators') currently served
/// publicly.
async fn served_custom_types(state: &AppState) -> std::collections::HashSet<String> {
    crate::policy::PublicTypes::load(&state.plugin_surface, &state.pool)
        .await
        .into_set()
}

/// Rows fetched per batch when rebuilding.
const REINDEX_PAGE: u32 = 200;

/// Told after a rebuild, which may have indexed entries the task of [`spawn`]
/// does not know to have timed blocks.
static REBUILT: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Rebuilds the whole index from the database.
///
/// # Errors
/// Propagates repository and index-write failures.
pub async fn reindex_all(state: &AppState) -> Result<usize, vyasa_common::AppError> {
    let Some(manager) = state.search_index.clone() else {
        return Err(vyasa_common::AppError::internal_msg(
            "search index unavailable. Tantivy allows a single writer, so this \
             fails while the server holds the index: stop it first, or use \
             POST /api/v1/search/reindex to rebuild in-process.",
        ));
    };

    let served = served_custom_types(state).await;
    let mut defs = crate::entry_fields::Definitions::default();
    let mut indexed = 0usize;
    let mut offset = 0u32;
    loop {
        let filter = PostFilter {
            limit: REINDEX_PAGE,
            offset,
            ..PostFilter::default()
        };
        let rows = state.posts.list(&filter).await?;
        if rows.is_empty() {
            break;
        }
        let count = u32::try_from(rows.len()).unwrap_or(REINDEX_PAGE);
        for row in &rows {
            let fields = crate::entry_fields::text_values(
                defs.of(&state.pool, row.post_type).await,
                &row.meta,
            );
            let terms = terms_for(&state.pool, row.id).await;
            match doc_for(row, &served, &fields, terms) {
                Some(doc) => {
                    manager.upsert(&doc)?;
                    indexed += 1;
                }
                // Sweep out anything previously indexed that no longer
                // qualifies, so a rebuild also acts as a repair.
                None => manager.delete(u64::try_from(row.id).unwrap_or_default())?,
            }
        }
        if count < REINDEX_PAGE {
            break;
        }
        offset += count;
    }
    REBUILT.notify_one();
    Ok(indexed)
}

/// Brings one type's entries in the index up to date: after the type
/// became public or non-public, or one of its fields was deleted or
/// changed kind (so a deleted field's text stops matching). Entries that
/// no longer qualify are removed. A server without an index does nothing.
///
/// # Errors
/// Propagates repository and index-write failures.
pub async fn reindex_type(
    state: &AppState,
    post_type: vyasa_db::content_models::PostType,
) -> Result<usize, vyasa_common::AppError> {
    let Some(manager) = state.search_index.clone() else {
        return Ok(0);
    };
    let served = served_custom_types(state).await;
    let mut defs = crate::entry_fields::Definitions::default();
    let mut indexed = 0usize;
    let mut offset = 0u32;
    loop {
        let filter = PostFilter {
            post_type: Some(post_type),
            limit: REINDEX_PAGE,
            offset,
            ..PostFilter::default()
        };
        let rows = state.posts.list(&filter).await?;
        if rows.is_empty() {
            break;
        }
        let count = u32::try_from(rows.len()).unwrap_or(REINDEX_PAGE);
        let mut docs = Vec::with_capacity(rows.len());
        for row in &rows {
            let fields = crate::entry_fields::text_values(
                defs.of(&state.pool, row.post_type).await,
                &row.meta,
            );
            let terms = terms_for(&state.pool, row.id).await;
            docs.push((
                u64::try_from(row.id).unwrap_or_default(),
                doc_for(row, &served, &fields, terms),
            ));
        }
        let manager = Arc::clone(&manager);
        indexed += tokio::task::spawn_blocking(move || {
            let mut n = 0usize;
            for (id, doc) in docs {
                match doc {
                    Some(doc) => {
                        manager.upsert(&doc)?;
                        n += 1;
                    }
                    None => manager.delete(id)?,
                }
            }
            Ok::<usize, vyasa_common::AppError>(n)
        })
        .await
        .map_err(|e| vyasa_common::AppError::internal_msg(format!("index task: {e}")))??;
        if count < REINDEX_PAGE {
            break;
        }
        offset += count;
    }
    REBUILT.notify_one();
    Ok(indexed)
}

/// Subscribes to post events and keeps the index current for the life of the
/// process.
///
/// Runs on a blocking-friendly path: index writes take a lock and commit, so
/// they are done inside `spawn_blocking` to keep them off the async runtime's
/// worker threads.
pub fn spawn(state: &AppState) {
    let Some(manager) = state.search_index.clone() else {
        tracing::warn!("search index unavailable; search falls back to SQL matching");
        return;
    };
    let mut indexer = Indexer {
        manager,
        posts: state.posts.clone(),
        pool: state.pool.clone(),
        surface: Arc::clone(&state.plugin_surface),
        due: HashMap::new(),
        // What opened or closed while the server was down has no event.
        scan_at: Some(Utc::now()),
    };
    let mut rx = events::subscribe();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                received = rx.recv() => match received {
                    Ok(event) => {
                        if let Some(id) = post_id_of(&event) {
                            indexer.refresh(id, event).await;
                        }
                    }
                    // Lagged means the bus dropped events under load; the index
                    // is now potentially stale, so say so rather than pretend.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("search indexer lagged {n} events; run `vyasa search reindex`");
                        indexer.scan_at = Some(Utc::now());
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                () = REBUILT.notified() => indexer.scan_at = Some(Utc::now()),
                () = tokio::time::sleep(indexer.wait()) => indexer.run_due().await,
            }
        }
    });
}

/// How long to wait after a failure before trying an entry again. Also the
/// longest sleep, so that a clock set forward is noticed.
const RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// The state of the task that [`spawn`] starts.
struct Indexer {
    manager: Arc<IndexManager>,
    posts: vyasa_core::post::PostService,
    pool: sqlx::PgPool,
    surface: Arc<crate::plugin_surface::PluginSurface>,
    /// When to index an entry again: the next time one of its timed blocks
    /// opens or closes, or soon after a failure.
    due: HashMap<i64, DateTime<Utc>>,
    /// When to look for all entries with timed blocks.
    scan_at: Option<DateTime<Utc>>,
}

impl Indexer {
    fn wait(&self) -> std::time::Duration {
        let next = self.due.values().chain(&self.scan_at).min();
        next.map_or(RETRY, |at| {
            (*at - Utc::now()).to_std().unwrap_or_default().min(RETRY)
        })
    }

    async fn run_due(&mut self) {
        let now = Utc::now();
        let mut ids: Vec<i64> = Vec::new();
        if self.scan_at.is_some_and(|at| at <= now) {
            match self.posts_with_timed_blocks().await {
                Ok(found) => {
                    self.scan_at = None;
                    ids = found;
                }
                Err(err) => {
                    tracing::warn!("could not look for timed blocks to index: {err}");
                    self.scan_at = Some(now + RETRY);
                }
            }
        }
        ids.extend(
            self.due
                .iter()
                .filter(|(_, at)| **at <= now)
                .map(|(id, _)| id),
        );
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            // Built for the indexer alone and never emitted: no listing or
            // old address changed.
            let event = Event::Updated(events::PostUpdated {
                post_id: id,
                was_public: true,
                prior_public_path: None,
                listing_changed: false,
            });
            self.refresh(id, event).await;
        }
    }

    async fn posts_with_timed_blocks(&self) -> Result<Vec<i64>, vyasa_common::AppError> {
        vyasa_db::repo::PostsRepo::new(self.pool.clone())
            .published_with_timed_blocks()
            .await
    }

    /// Applies an event of the entry `id`, and notes when to come back to it.
    async fn refresh(&mut self, id: i64, event: Event) {
        let next = self.apply(id, event).await.unwrap_or_else(|err| {
            // A failed index write must never take the server down.
            tracing::warn!("search index update failed: {err}");
            Some(Utc::now() + RETRY)
        });
        match next {
            Some(at) => self.due.insert(id, at),
            None => self.due.remove(&id),
        };
    }

    /// Returns when the entry's text next changes by itself.
    async fn apply(
        &self,
        id: i64,
        event: Event,
    ) -> Result<Option<DateTime<Utc>>, vyasa_common::AppError> {
        // Resolve the row first: the pipeline's lookup is synchronous, but
        // reading the post is not.
        let fetched = match self.posts.get(id).await {
            Ok(row) => Some(row),
            Err(vyasa_common::AppError::NotFound { .. }) => None,
            Err(err) => return Err(err),
        };
        let mut next = None;
        let mut doc = None;
        if let Some(row) = &fetched {
            let served = crate::policy::PublicTypes::load(&self.surface, &self.pool)
                .await
                .into_set();
            let mut defs = crate::entry_fields::Definitions::default();
            let fields = crate::entry_fields::text_values(
                defs.of(&self.pool, row.post_type).await,
                &row.meta,
            );
            let terms = terms_for(&self.pool, row.id).await;
            // Read before the text is taken: a block that changes in between
            // is then due at once, not missed.
            let boundary = vyasa_themes::next_timed_boundary(&blocks_of(row));
            doc = doc_for(row, &served, &fields, terms);
            next = boundary.filter(|_| doc.is_some());
        }

        let manager = Arc::clone(&self.manager);
        tokio::task::spawn_blocking(move || {
            vyasa_search::pipeline::handle_event(&manager, event, &|_| doc.clone())
        })
        .await
        .map_err(|e| vyasa_common::AppError::internal_msg(format!("index task: {e}")))??;
        Ok(next)
    }
}

const fn post_id_of(event: &Event) -> Option<i64> {
    match event {
        Event::Published(p) => Some(p.post_id),
        Event::Updated(p) => Some(p.post_id),
        Event::Restored(p) => Some(p.post_id),
        Event::Trashed(p) => Some(p.post_id),
        Event::Deleted(p) => Some(p.post_id),
        _ => None,
    }
}

/// Rebuilds the index at boot when it does not match the database.
///
/// A freshly started instance has an empty index — or, after downtime, one
/// missing everything published while it was away. Neither is visible from
/// the event bus, which only carries what happens next, so a new server
/// behind a load balancer would answer searches with nothing and no error.
///
/// Compares counts rather than diffing: the check runs once, an exact
/// answer would cost a full scan, and the only decision it drives is
/// whether to rebuild.
///
/// Runs in the background — a large index must not hold up serving, and a
/// site with a stale index still answers every other request.
pub fn converge_on_boot(state: &AppState) {
    let Some(manager) = state.search_index.clone() else {
        return;
    };
    let state = state.clone();
    tokio::spawn(async move {
        let published = match searchable_count(&state).await {
            Ok(n) => u64::try_from(n).unwrap_or(0),
            Err(e) => {
                tracing::warn!("could not check the search index: {e}");
                return;
            }
        };
        let indexed = manager.doc_count();
        if indexed == published {
            tracing::debug!(indexed, "search index is in step");
            return;
        }
        tracing::info!(
            indexed,
            published,
            "search index is out of step; rebuilding it"
        );
        match reindex_all(&state).await {
            Ok(n) => tracing::info!("search index rebuilt with {n} posts"),
            Err(e) => tracing::warn!("search index rebuild failed: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_marked_noindex_stays_out_of_search() {
        assert!(asks_noindex(&serde_json::json!({"seo_noindex": true})));
        assert!(!asks_noindex(&serde_json::json!({"seo_noindex": false})));
        assert!(!asks_noindex(&serde_json::json!({})));
    }

    #[test]
    fn only_publicly_served_types_are_searchable() {
        use vyasa_db::content_models::PostType;
        let ticket = PostType::register("support-ticket").expect("registers");
        let mut served = std::collections::HashSet::new();

        // Core content is always searchable; patterns never are.
        assert!(type_is_searchable(PostType::Post, &served));
        assert!(type_is_searchable(PostType::Page, &served));
        assert!(!type_is_searchable(PostType::Block, &served));

        // A plugin type joins search only while its plugin serves it
        // publicly — otherwise results would point at 404s, or leak a
        // type declared private.
        assert!(!type_is_searchable(ticket, &served));
        served.insert("support-ticket".to_owned());
        assert!(type_is_searchable(ticket, &served));
    }

    fn timed(
        text: &str,
        from: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    ) -> serde_json::Value {
        serde_json::json!({"schema_version": 1, "blocks": [{
            "kind": "timed",
            "attrs": {"from": from.map(|at| at.to_rfc3339()), "until": until.map(|at| at.to_rfc3339())},
            "children": [{"kind": "paragraph", "attrs": {"text": text}}],
        }]})
    }

    #[tokio::test]
    async fn the_index_follows_a_timed_block_as_it_opens_and_closes() {
        let db = vyasa_testkit::TestDb::new().await;
        let state = crate::authz::tests::test_state(&db);
        vyasa_db::repo::UsersRepo::new(db.pool().clone())
            .insert(&vyasa_db::repo::NewUser {
                id: 96_401,
                email: "timed@example.test",
                username: "timedauthor",
                display_name: "Timed Author",
                password_hash: None,
                role: vyasa_db::models::Role::Author,
                bio: "",
            })
            .await
            .unwrap();
        let start = Utc::now();
        let hour = chrono::Duration::hours(1);
        let repo = vyasa_db::repo::PostsRepo::new(db.pool().clone());
        let rows = [
            (96_402, timed("marigold", Some(start + hour), None)),
            (96_403, timed("tamarind", None, Some(start + hour))),
            (
                96_404,
                serde_json::json!({"schema_version": 1, "blocks": [
                {"kind": "paragraph", "attrs": {"text": "a timed talk"}}]}),
            ),
        ];
        for (id, content) in rows {
            repo.insert(&vyasa_db::repo::NewPost {
                id,
                post_type: vyasa_db::content_models::PostType::Post,
                status: PostStatus::Published,
                slug: format!("timed-{id}"),
                title: format!("Entry {id}"),
                content,
                excerpt: None,
                author_id: 96_401,
                parent_id: None,
                meta: serde_json::json!({}),
                published_at: Some(start),
                scheduled_for: None,
                password_hash: None,
                layout: None,
                position: 0,
                path_prefix: None,
            })
            .await
            .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut indexer = Indexer {
            manager: Arc::new(IndexManager::open(dir.path()).unwrap()),
            posts: state.posts.clone(),
            pool: state.pool.clone(),
            surface: Arc::clone(&state.plugin_surface),
            due: HashMap::new(),
            scan_at: Some(start),
        };
        let finds = |indexer: &Indexer, word: &str| {
            !indexer
                .manager
                .search(word, None, 10, 0)
                .unwrap()
                .is_empty()
        };

        indexer.run_due().await;
        assert!(!finds(&indexer, "marigold"), "not open yet");
        assert!(finds(&indexer, "tamarind"), "still open");
        // Only the two entries that change by themselves are watched.
        let mut watched: Vec<i64> = indexer.due.keys().copied().collect();
        watched.sort_unstable();
        assert_eq!(watched, [96_402, 96_403]);
        assert!(indexer.scan_at.is_none());
        assert!(indexer
            .due
            .values()
            .all(|at| (*at - start - hour).abs() < chrono::Duration::seconds(1)));

        // The hour passes: the window moves in the database, without an event.
        for (id, content) in [
            (96_402_i64, timed("marigold", Some(start - hour), None)),
            (96_403, timed("tamarind", None, Some(start - hour))),
        ] {
            sqlx::query("UPDATE posts SET content = $2 WHERE id = $1")
                .bind(id)
                .bind(content)
                .execute(db.pool())
                .await
                .unwrap();
            indexer.due.insert(id, start);
        }
        assert_eq!(indexer.wait(), std::time::Duration::ZERO);
        indexer.run_due().await;
        assert!(finds(&indexer, "marigold"), "opened");
        assert!(!finds(&indexer, "tamarind"), "closed");
        assert!(indexer.due.is_empty(), "nothing left to wait for");

        // A database that does not answer costs no entry its place.
        db.pool().close().await;
        indexer.due.insert(96_402, start);
        indexer.run_due().await;
        assert!(finds(&indexer, "marigold"));
        assert!(indexer.due[&96_402] > Utc::now(), "tried again later");
    }
}
