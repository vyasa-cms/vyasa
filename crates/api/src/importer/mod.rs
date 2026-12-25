//! WordPress → Vyasa importer (feature `importer`).
//!
//! Reads a source WP database **read-only** through [`wp::WpSource`],
//! converts post HTML to block documents ([`html_to_blocks`]), maps
//! entities while remembering `source-id → new-id` pairs in row meta for
//! idempotent re-runs, and downloads media attachments with bounded
//! concurrency.

mod addresses;
pub mod html_to_blocks;
pub mod media;
pub mod pg_source;
mod rcdom;
pub mod wp;

use std::collections::HashMap;

use vyasa_common::AppError;

/// Knobs for one import run.
#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// Base URL of the source uploads directory (joins with attachment
    /// `_wp_attached_file` meta values).
    pub media_url: Option<String>,
    /// Parse + report only; write nothing.
    pub dry_run: bool,
    /// Concurrent media downloads (bounded, default 4).
    pub media_concurrency: usize,
}

/// Counters returned by a completed run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Users created.
    pub users: usize,
    /// Posts + pages imported.
    pub posts: usize,
    /// Terms imported.
    pub terms: usize,
    /// Comments imported.
    pub comments: usize,
    /// Media items fetched.
    pub media: usize,
    /// Posts whose conversion emitted warnings (need manual review).
    pub warnings: Vec<String>,
    /// Entities skipped because already imported (idempotency).
    pub skipped: usize,
    /// Categories and tags whose slug already existed here: posts get the
    /// existing term instead of a new one.
    pub terms_matched: usize,
    /// Approved comments on a post that is not imported (a custom post
    /// type or a trashed post); they are left out.
    pub comments_without_post: usize,
}

impl ImportReport {
    /// Human-readable summary printed by the CLI.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "import complete: {} users, {} posts, {} terms, {} comments, \
             {} media, {} skipped, {} terms matched by slug, \
             {} comments on posts that were not imported",
            self.users,
            self.posts,
            self.terms,
            self.comments,
            self.media,
            self.skipped,
            self.terms_matched,
            self.comments_without_post,
        )
    }
}

/// Source-id map key stored in row meta:
/// `_wp_import:{kind}:{source_id}`.
#[must_use]
pub fn import_meta_key(kind: &str, source_id: i64) -> String {
    format!("_wp_import:{kind}:{source_id}")
}

/// Convenience: build meta containing the import pointer.
#[must_use]
pub fn meta_with(kind: &str, source_id: i64) -> serde_json::Value {
    serde_json::json!({ import_meta_key(kind, source_id): source_id })
}

/// Runs a full import from `source` into the destination pool.
///
/// # Errors
/// Returns [`AppError::Db`] on repository failures; per-entity problems are
/// collected into [`ImportReport::warnings`] instead of aborting.
#[expect(
    clippy::too_many_lines,
    reason = "one pass per entity kind, in dependency order"
)]
pub async fn run<S: wp::WpSource>(
    source: &S,
    dest: &sqlx::PgPool,
    opts: &ImportOptions,
) -> Result<ImportReport, AppError> {
    if let Some(base) = &opts.media_url {
        media::check_media_url(base)?;
    }
    let mut report = ImportReport::default();
    let dest_pool = vyasa_db::repo::PostsRepo::new(dest.clone());
    let users_repo = vyasa_db::repo::UsersRepo::new(dest.clone());
    let terms_repo = vyasa_db::repo::TermsRepo::new(dest.clone());
    let comments_repo = vyasa_db::repo::CommentsRepo::new(dest.clone());
    let sources_repo = vyasa_db::repo::ImportedSourcesRepo::new(dest.clone());

    // ---- users ----
    let mut user_map: HashMap<i64, i64> = HashMap::new();
    for wu in source.users().await? {
        // Idempotency by email (unique in both systems).
        match users_repo.get_by_email(&wu.email).await {
            // An account that has not confirmed its address is not this
            // author: their posts go to the fallback administrator.
            Ok(row) if row.email_verified_at.is_none() => {
                report.warnings.push(format!(
                    "user {}: the account here with this address is not confirmed; \
                     their posts are attributed to an administrator",
                    wu.login
                ));
                continue;
            }
            Ok(row) => {
                user_map.insert(wu.id, row.id);
                report.skipped += 1;
                continue;
            }
            Err(AppError::NotFound { .. }) => {}
            Err(e) => return Err(e),
        }
        if opts.dry_run {
            report.users += 1;
            continue;
        }
        // A random password nobody knows: the imported author signs in by
        // resetting it. No account is created without a real hash.
        let hash =
            match vyasa_core::user::password::hash_password(&crate::importer::random_password()) {
                Ok(h) => h,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("user {}: password hash: {e}", wu.login));
                    continue;
                }
            };
        match users_repo
            .insert(&vyasa_db::repo::NewUser {
                id: vyasa_common::next_id_i64(),
                email: &wu.email,
                username: &wu.login,
                display_name: &wu.display_name,
                password_hash: Some(&hash),
                role: vyasa_db::models::Role::Author,
                bio: "",
            })
            .await
        {
            Ok(row) => {
                user_map.insert(wu.id, row.id);
                report.users += 1;
            }
            Err(e) => report.warnings.push(format!("user {}: {e}", wu.login)),
        }
    }

    // ---- terms ----
    let mut term_map: HashMap<i64, i64> = HashMap::new();
    for wt in source.terms().await? {
        let key = import_meta_key("term", wt.id);
        if let Some(existing) = terms_repo.find_id_by_import_key(&key).await? {
            term_map.insert(wt.id, existing);
            report.skipped += 1;
            continue;
        }
        let taxonomy = match wt.taxonomy.as_str() {
            "category" => vyasa_db::content_models::Taxonomy::Category,
            _ => vyasa_db::content_models::Taxonomy::Tag,
        };
        // A term of the same taxonomy and slug made here before the import
        // is the one posts get (slugs are unique per taxonomy).
        match terms_repo.get_by_slug(taxonomy, &wt.slug).await {
            Ok(row) => {
                term_map.insert(wt.id, row.id);
                report.terms_matched += 1;
                continue;
            }
            Err(AppError::NotFound { .. }) => {}
            Err(e) => return Err(e),
        }
        if opts.dry_run {
            report.terms += 1;
            continue;
        }
        let meta = meta_with("term", wt.id);
        match terms_repo
            .insert(&vyasa_db::repo::NewTerm {
                id: vyasa_common::next_id_i64(),
                taxonomy,
                name: &wt.name,
                slug: &wt.slug,
                parent_id: None,
                meta,
            })
            .await
        {
            Ok(row) => {
                term_map.insert(wt.id, row.id);
                report.terms += 1;
            }
            Err(e) => report.warnings.push(format!("term {}: {e}", wt.slug)),
        }
    }

    // ---- posts (+ pages), newest last so parents pre-exist ----
    let author_fallback = first_admin_id(dest).await?;
    let mut post_map: HashMap<i64, i64> = HashMap::new();
    let mut addresses: HashMap<i64, Vec<String>> = source.addresses().await?.into_iter().collect();
    for wp in source.posts().await? {
        let key = import_meta_key("post", wp.id);
        if let Some(existing) = dest_pool.find_id_by_import_key(&key).await? {
            // Terms are not re-applied to a post imported earlier: it may
            // have been edited here since.
            post_map.insert(wp.id, existing);
            report.skipped += 1;
            continue;
        }
        let (doc, warnings) = html_to_blocks::convert(&wp.content_html);
        if !warnings.is_empty() && !opts.dry_run {
            for w in &warnings {
                report
                    .warnings
                    .push(format!("post {} ({}): {w}", wp.id, wp.slug));
            }
        }
        if opts.dry_run {
            // No row is written; the entry lets the comment pass count the
            // comments the real run would import.
            post_map.insert(wp.id, 0);
            report.posts += 1;
            continue;
        }
        let author = *user_map.get(&wp.author_id).unwrap_or(&author_fallback);
        let published = wp.status == "publish";
        let ptype = if wp.post_type == "page" {
            vyasa_db::content_models::PostType::Page
        } else {
            vyasa_db::content_models::PostType::Post
        };
        let mut meta = meta_with("post", wp.id);
        if let Some(obj) = meta.as_object_mut() {
            for (k, v) in &wp.meta {
                // `meta.fields` holds custom field values, which are only
                // ever written through the fields' validation; a WordPress
                // post meta key of that name is dropped, and said so.
                if k == "fields" {
                    report.warnings.push(format!(
                        "post {} ({}): the post meta key \"fields\" was not imported (reserved \
                         for custom field values)",
                        wp.id, wp.slug
                    ));
                    continue;
                }
                obj.insert(k.clone(), v.clone());
            }
        }
        match dest_pool
            .insert(&vyasa_db::repo::NewPost {
                id: vyasa_common::next_id_i64(),
                layout: None,
                post_type: ptype,
                status: if published {
                    vyasa_db::content_models::PostStatus::Published
                } else {
                    vyasa_db::content_models::PostStatus::Draft
                },
                slug: wp.slug.clone(),
                title: wp.title.clone(),
                content: serde_json::to_value(&doc).unwrap_or_default(),
                excerpt: Some(wp.excerpt.clone()),
                author_id: author,
                parent_id: None,
                meta,
                // WordPress's own publish date; the import time only when
                // the copy has none.
                published_at: published.then(|| wp.published_at.unwrap_or_else(chrono::Utc::now)),
                scheduled_for: None,
                password_hash: None,
                position: 0,
                path_prefix: None,
            })
            .await
        {
            Ok(row) => {
                post_map.insert(wp.id, row.id);
                report.posts += 1;
                // A later run skips this post, so a source not kept now is
                // not kept at all; the report says so.
                if let Err(e) = sources_repo
                    .insert(row.id, &wp.content_html, &warnings)
                    .await
                {
                    report.warnings.push(format!(
                        "post {} ({}): the original HTML was not kept: {e}",
                        wp.id, wp.slug
                    ));
                }
                if let Some(old) = addresses.remove(&wp.id) {
                    if let Err(e) = sources_repo.add_addresses(row.id, &old).await {
                        report.warnings.push(format!(
                            "post {} ({}): its old addresses were not kept: {e}",
                            wp.id, wp.slug
                        ));
                    }
                }
                let term_ids: Vec<i64> = wp
                    .term_ids
                    .iter()
                    .filter_map(|t| term_map.get(t).copied())
                    .collect();
                if !term_ids.is_empty() {
                    if let Err(e) = terms_repo.set_post_terms(row.id, &term_ids).await {
                        report
                            .warnings
                            .push(format!("post {} ({}): terms: {e}", wp.id, wp.slug));
                    }
                }
            }
            Err(e) => report.warnings.push(format!("post {}: {e}", wp.slug)),
        }
    }

    // ---- comments (ordered by id, so a parent comes before its replies) ----
    let mut comment_map: HashMap<i64, i64> = HashMap::new();
    for wc in source.comments().await? {
        let key = import_meta_key("comment", wc.id);
        if let Some(existing) = comments_repo.find_id_by_import_key(&key).await? {
            // A reply imported on a later run still finds this parent.
            comment_map.insert(wc.id, existing);
            report.skipped += 1;
            continue;
        }
        let Some(post_id) = post_map.get(&wc.post_id) else {
            report.comments_without_post += 1;
            continue;
        };
        if opts.dry_run {
            report.comments += 1;
            continue;
        }
        let parent = wc.parent_id.and_then(|p| comment_map.get(&p).copied());
        match comments_repo
            .insert_imported(
                *post_id,
                parent,
                &wc.author_name,
                &wc.author_email,
                &wc.content_html,
                &key,
                wc.created_at,
            )
            .await
        {
            Ok(id) => {
                comment_map.insert(wc.id, id);
                report.comments += 1;
            }
            Err(e) => report.warnings.push(format!("comment {}: {e}", wc.id)),
        }
    }

    // ---- media ----
    if opts.dry_run {
        report.media = source.attachments().await?.len();
    } else if let Some(base) = &opts.media_url {
        let media_dir = std::env::var("VYASA_MEDIA_DIR").unwrap_or_else(|_| "media".to_owned());
        let service = vyasa_core::media::MediaService::new(
            vyasa_db::repo::MediaRepo::new(dest.clone()),
            std::sync::Arc::new(vyasa_core::media::storage::LocalFsBackend::new(
                std::path::PathBuf::from(media_dir),
            )),
            dest.clone(),
        );
        let attachments = source.attachments().await?;
        let items: Vec<(String, String)> = attachments
            .iter()
            .map(|(id, name, path)| {
                let _ = id;
                (
                    name.clone(),
                    format!("{}/{}", base.trim_end_matches('/'), path),
                )
            })
            .collect();
        for (name, result) in crate::importer::media::download_many(
            &service,
            author_fallback,
            items,
            opts.media_concurrency,
        )
        .await
        {
            match result {
                crate::importer::media::MediaOutcome::Stored(_) => report.media += 1,
                crate::importer::media::MediaOutcome::AlreadyThere(_) => report.skipped += 1,
                crate::importer::media::MediaOutcome::Failed(e) => {
                    report.warnings.push(format!("media {name}: {e}"));
                }
            }
        }
    }

    Ok(report)
}

async fn first_admin_id(pool: &sqlx::PgPool) -> Result<i64, AppError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT id FROM users WHERE role = 'admin' AND email_verified_at IS NOT NULL
         ORDER BY id LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::db(e.to_string()))?
    .ok_or_else(|| AppError::validation("destination has no admin user; create one first"))
}

/// A random password (256 bits from the OS) for an imported account; it is
/// never shown, so the account is usable only after a password reset.
fn random_password() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// CLI entry: `vyasa import wp --database-url … [--media-url …] [--dry-run]`.
///
/// # Errors
/// Returns [`AppError`] on connect/validation failure; entity-level issues
/// are reported in the summary instead of failing the run.
pub async fn run_cli(
    config: &vyasa_common::VyasaConfig,
    wp_database_url: &str,
    media_url: Option<String>,
    dry_run: bool,
) -> Result<ImportReport, AppError> {
    let source = crate::importer::pg_source::PgWpSource::connect(wp_database_url).await?;
    let pool = vyasa_db::pool(config).await?;
    let opts = ImportOptions {
        media_url,
        dry_run,
        media_concurrency: 4,
    };
    let report = run(&source, &pool, &opts).await?;
    eprintln!("{}", report.summary());
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    Ok(report)
}

#[cfg(all(test, feature = "importer"))]
mod wp_import_tests {
    #![allow(clippy::pedantic, clippy::unwrap_used)]

    use super::{run, ImportOptions};
    use crate::importer::wp::WpSource;
    use vyasa_common::AppError;
    use vyasa_testkit::TestDb;

    struct FixtureSource {
        users: Vec<crate::importer::wp::WpUser>,
        posts: Vec<crate::importer::wp::WpPost>,
        terms: Vec<crate::importer::wp::WpTerm>,
        comments: Vec<crate::importer::wp::WpComment>,
    }

    impl WpSource for FixtureSource {
        async fn users(&self) -> Result<Vec<crate::importer::wp::WpUser>, AppError> {
            Ok(self.users.clone())
        }
        async fn posts(&self) -> Result<Vec<crate::importer::wp::WpPost>, AppError> {
            Ok(self.posts.clone())
        }
        async fn terms(&self) -> Result<Vec<crate::importer::wp::WpTerm>, AppError> {
            Ok(self.terms.clone())
        }
        async fn comments(&self) -> Result<Vec<crate::importer::wp::WpComment>, AppError> {
            Ok(self.comments.clone())
        }
    }

    fn fixture() -> FixtureSource {
        use crate::importer::wp::{WpComment, WpPost, WpTerm, WpUser};
        FixtureSource {
            users: vec![WpUser {
                id: 1,
                login: "alice".into(),
                email: "alice@example.com".into(),
                display_name: "Alice Author".into(),
            }],
            posts: vec![
                WpPost {
                    id: 100,
                    post_type: "post".into(),
                    status: "publish".into(),
                    slug: "wp-hello".into(),
                    title: "Hello from WP".into(),
                    content_html: "<h2>Welcome</h2><p>This is <strong>bold</strong> text \
                                   with a <a href=\"https://example.com\">link</a>.</p>\
                                   <ul><li>one</li><li>two</li></ul>\
                                   <figure><img src=\"https://cdn.example.com/pic.jpg\" alt=\"pic\">\
                                   <figcaption>a pic</figcaption></figure>\
                                   <blockquote><p>quoted words</p></blockquote>"
                        .into(),
                    excerpt: "an excerpt".into(),
                    author_id: 1,
                    meta: Vec::new(),
                    term_ids: Vec::new(),
                    published_at: None,
                },
                WpPost {
                    id: 101,
                    post_type: "page".into(),
                    status: "publish".into(),
                    slug: "about-page".into(),
                    title: "About".into(),
                    content_html: "<p>About us page body.</p>".into(),
                    excerpt: String::new(),
                    author_id: 1,
                    meta: Vec::new(),
                    term_ids: Vec::new(),
                    published_at: None,
                },
            ],
            terms: vec![
                WpTerm { id: 10, taxonomy: "category".into(), name: "News".into(), slug: "news".into() },
                WpTerm { id: 11, taxonomy: "post_tag".into(), name: "rust".into(), slug: "rust".into() },
            ],
            comments: vec![WpComment {
                id: 500,
                post_id: 100,
                parent_id: None,
                author_name: "Bob".into(),
                author_email: "bob@example.com".into(),
                content_html: "<p>Nice site!</p>".into(),
                created_at: None,
            }],
        }
    }

    fn opts(dry_run: bool) -> ImportOptions {
        ImportOptions {
            media_url: None,
            dry_run,
            media_concurrency: 4,
        }
    }

    #[tokio::test]
    async fn a_post_that_converted_with_warnings_keeps_them_with_its_source() {
        let db = TestDb::new().await;
        let pool = db.pool().clone();
        sqlx::query(
            "INSERT INTO users (id, email, username, display_name, role, email_verified_at)
             VALUES (83_101, 'a@example.com', 'a', 'A', 'admin', now())",
        )
        .execute(&pool)
        .await
        .expect("admin");
        let mut source = fixture();
        source.posts[1].content_html = "<p>Body</p><script>old()</script>".into();

        run(&source, &pool, &opts(true)).await.expect("dry run");
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM imported_sources")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(kept, 0, "a dry run keeps nothing");

        run(&source, &pool, &opts(false)).await.expect("import");

        let (html, warnings): (String, serde_json::Value) = sqlx::query_as(
            "SELECT s.html, s.warnings FROM imported_sources s JOIN posts p ON p.id = s.post_id
             WHERE p.slug = 'about-page'",
        )
        .fetch_one(&pool)
        .await
        .expect("source");
        assert_eq!(html, source.posts[1].content_html);
        assert!(warnings[0].as_str().is_some(), "{warnings}");
        pool.close().await;
    }

    #[tokio::test]
    async fn wp_import_counts_blocks_and_idempotency() {
        let db = TestDb::new().await;
        let pool = db.pool().clone();
        let users = vyasa_db::repo::UsersRepo::new(pool.clone());
        let hash = vyasa_core::user::password::hash_password("pw-secret-1").unwrap();
        users
            .insert(&vyasa_db::repo::NewUser {
                id: 83_001,
                email: "admin-import@example.com",
                username: "adminimport",
                display_name: "AdminImport",
                password_hash: Some(&hash),
                role: vyasa_db::models::Role::Admin,
                bio: "",
            })
            .await
            .expect("seed admin");

        let source = fixture();

        // Dry run: counts only.
        let dry = run(&source, &pool, &opts(true)).await.expect("dry run");
        assert_eq!(dry.posts, 2);
        assert_eq!(dry.terms, 2);
        assert_eq!(dry.comments, 1);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM posts")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(count, 0, "dry-run must not write");

        // Real run.
        let report = run(&source, &pool, &opts(false)).await.expect("import");
        assert_eq!(report.users, 1);
        assert_eq!(report.posts, 2);
        assert_eq!(report.terms, 2);
        assert_eq!(report.comments, 1);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        // Converted blocks for the sample post.
        let row: (serde_json::Value,) =
            sqlx::query_as("SELECT content FROM posts WHERE slug = 'wp-hello'")
                .fetch_one(&pool)
                .await
                .expect("row");
        let doc = row.0;
        assert_eq!(doc["schema_version"], 1);
        let kinds: Vec<&str> = doc["blocks"]
            .as_array()
            .expect("array")
            .iter()
            .map(|b| b["kind"].as_str().expect("kind"))
            .collect();
        assert!(kinds.contains(&"heading"), "{kinds:?}");
        assert!(kinds.contains(&"list"), "{kinds:?}");
        assert!(kinds.contains(&"image"), "{kinds:?}");
        assert!(kinds.contains(&"quote"), "{kinds:?}");
        let para = doc["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["kind"] == "paragraph")
            .expect("paragraph");
        let para_s = para.to_string();
        assert!(para_s.contains("<strong>bold</strong>"), "{para_s}");
        assert!(para_s.contains("https://example.com"), "{para_s}");

        // The HTML each post was converted from is kept beside it.
        let kept: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.slug, s.html FROM imported_sources s JOIN posts p ON p.id = s.post_id
             ORDER BY p.slug",
        )
        .fetch_all(&pool)
        .await
        .expect("sources");
        assert_eq!(
            kept,
            [("about-page", 1), ("wp-hello", 0)]
                .map(|(slug, i)| (slug.to_owned(), source.posts[i].content_html.clone()))
        );

        // Re-run is idempotent.
        let rerun = run(&source, &pool, &opts(false)).await.expect("rerun");
        assert_eq!(rerun.posts, 0);
        assert_eq!(rerun.users, 0);
        assert_eq!(
            rerun.skipped, 6,
            "2 posts + 1 user + 2 terms + 1 comment skipped"
        );
        pool.close().await;
    }

    /// A category whose slug already exists here is the one the posts get,
    /// and a comment on a post that is not imported is counted, the same
    /// way in the dry run and the real run.
    #[tokio::test]
    async fn an_existing_term_is_reused_and_orphan_comments_are_counted() {
        let db = TestDb::new().await;
        let pool = db.pool().clone();
        seed_admin(&pool).await;
        let terms = vyasa_db::repo::TermsRepo::new(pool.clone());
        let existing = terms
            .insert(&vyasa_db::repo::NewTerm {
                id: vyasa_common::next_id_i64(),
                taxonomy: vyasa_db::content_models::Taxonomy::Category,
                name: "News here",
                slug: "news",
                parent_id: None,
                meta: serde_json::json!({}),
            })
            .await
            .expect("existing term");

        let mut source = fixture();
        source.posts[0].term_ids = vec![10];
        source.comments.push(crate::importer::wp::WpComment {
            id: 501,
            post_id: 999,
            parent_id: None,
            author_name: "Eve".into(),
            author_email: "eve@example.com".into(),
            content_html: "<p>on a custom post type</p>".into(),
            created_at: None,
        });

        let dry = run(&source, &pool, &opts(true)).await.expect("dry run");
        let report = run(&source, &pool, &opts(false)).await.expect("import");
        for r in [&dry, &report] {
            assert_eq!(r.terms, 1, "only the tag is new");
            assert_eq!(r.terms_matched, 1);
            assert_eq!(r.comments, 1);
            assert_eq!(r.comments_without_post, 1);
        }
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let post_id: i64 = sqlx::query_scalar("SELECT id FROM posts WHERE slug = 'wp-hello'")
            .fetch_one(&pool)
            .await
            .expect("post");
        assert_eq!(
            terms.list_for_post(post_id).await.expect("post terms"),
            vec![existing.id]
        );
        pool.close().await;
    }

    /// Storing the same fetched file again (a second run of the import)
    /// writes nothing and points at the first copy.
    #[tokio::test]
    async fn a_file_already_stored_is_not_stored_again() {
        use crate::importer::media::{store, MediaOutcome};
        let db = TestDb::new().await;
        let pool = db.pool().clone();
        seed_admin(&pool).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let service = vyasa_core::media::MediaService::new(
            vyasa_db::repo::MediaRepo::new(pool.clone()),
            std::sync::Arc::new(vyasa_core::media::storage::LocalFsBackend::new(
                dir.path().to_path_buf(),
            )),
            pool.clone(),
        );
        let bytes = b"%PDF-1.4 imported attachment".to_vec();
        let MediaOutcome::Stored(first) = store(&service, 83_001, "doc.pdf", bytes.clone()).await
        else {
            panic!("first store");
        };
        assert_eq!(
            store(&service, 83_001, "doc.pdf", bytes).await,
            MediaOutcome::AlreadyThere(first)
        );
        // An SVG is stored sanitised (no XML declaration, no comment), so
        // its raw bytes never match the stored row; the check compares
        // what would be stored.
        let svg = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- drawn in an editor -->\n\
                    <svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\">\
                    <rect width=\"10\" height=\"10\" class=\"logo\"/></svg>"
            .to_vec();
        let MediaOutcome::Stored(logo) = store(&service, 83_001, "logo.svg", svg.clone()).await
        else {
            panic!("first svg store");
        };
        assert_eq!(
            store(&service, 83_001, "logo.svg", svg).await,
            MediaOutcome::AlreadyThere(logo)
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(rows, 2);
        pool.close().await;
    }

    /// A WordPress author whose address belongs to an account here that
    /// has not confirmed it does not become that account: the posts go to
    /// the administrator, and the report says so.
    #[tokio::test]
    async fn an_unconfirmed_account_does_not_inherit_imported_posts() {
        let db = TestDb::new().await;
        let pool = db.pool().clone();
        let users = vyasa_db::repo::UsersRepo::new(pool.clone());
        users
            .insert(&vyasa_db::repo::NewUser {
                id: 83_001,
                email: "admin-import@example.com",
                username: "adminimport",
                display_name: "AdminImport",
                password_hash: None,
                role: vyasa_db::models::Role::Admin,
                bio: "",
            })
            .await
            .expect("seed admin");
        users
            .insert_unconfirmed(
                &vyasa_db::repo::NewUser {
                    id: 83_002,
                    email: "Alice@example.com",
                    username: "alice-a2b3c4",
                    display_name: "Pending Alice",
                    password_hash: None,
                    role: vyasa_db::models::Role::Subscriber,
                    bio: "",
                },
                None,
            )
            .await
            .expect("unconfirmed account");

        let report = run(&fixture(), &pool, &opts(false)).await.expect("import");
        assert_eq!(report.posts, 2);
        assert_eq!(report.users, 0);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("alice") && w.contains("not confirmed")),
            "{:?}",
            report.warnings
        );
        let authors: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT author_id FROM posts")
            .fetch_all(&pool)
            .await
            .expect("authors");
        assert_eq!(authors, vec![83_001]);
        pool.close().await;
    }

    /// A WordPress post meta key named `fields` would land in
    /// `meta.fields`, where custom field values live, without passing
    /// their validation. It is dropped and reported; other keys import.
    #[tokio::test]
    async fn a_meta_key_named_fields_is_not_imported_unchecked() {
        let db = TestDb::new().await;
        let pool = db.pool().clone();
        vyasa_db::repo::UsersRepo::new(pool.clone())
            .insert(&vyasa_db::repo::NewUser {
                id: 83_001,
                email: "admin-import@example.com",
                username: "adminimport",
                display_name: "AdminImport",
                password_hash: None,
                role: vyasa_db::models::Role::Admin,
                bio: "",
            })
            .await
            .expect("seed admin");
        let mut source = fixture();
        source.posts[0].meta = vec![
            (
                "fields".into(),
                serde_json::json!({"link": "javascript:alert(1)"}),
            ),
            ("subtitle".into(), serde_json::json!("kept")),
        ];
        let report = run(&source, &pool, &opts(false)).await.expect("import");
        assert_eq!(report.posts, 2);
        assert!(
            report.warnings.iter().any(|w| w.contains("\"fields\"")),
            "{:?}",
            report.warnings
        );
        let meta: serde_json::Value =
            sqlx::query_scalar("SELECT meta FROM posts WHERE slug = 'wp-hello'")
                .fetch_one(&pool)
                .await
                .expect("row");
        assert!(meta.get("fields").is_none(), "{meta}");
        assert_eq!(meta["subtitle"], "kept");
        pool.close().await;
    }

    async fn seed_admin(pool: &sqlx::PgPool) {
        vyasa_db::repo::UsersRepo::new(pool.clone())
            .insert(&vyasa_db::repo::NewUser {
                id: 83_001,
                email: "admin-import@example.com",
                username: "adminimport",
                display_name: "AdminImport",
                password_hash: None,
                role: vyasa_db::models::Role::Admin,
                bio: "",
            })
            .await
            .unwrap();
    }

    /// The Postgres reader against a WordPress schema shaped as pgloader
    /// loads it (lower-cased names, numeric ids, zero dates as NULL): the
    /// whole import runs, keeps WordPress's dates and terms, threads a
    /// reply under its parent comment, and reads attachment paths.
    #[tokio::test]
    async fn pg_source_imports_a_pgloader_copy_of_wordpress() {
        use chrono::TimeZone as _;

        let db = TestDb::new().await;
        let pool = db.pool().clone();
        seed_admin(&pool).await;
        sqlx::raw_sql(include_str!("testdata/wp_pgloader.sql"))
            .execute(&pool)
            .await
            .expect("load the WordPress fixture");
        let source = crate::importer::pg_source::PgWpSource::connect(db.url())
            .await
            .expect("connect");

        assert_eq!(
            source.attachments().await.expect("attachments"),
            vec![(20, "photo.jpg".to_owned(), "2024/05/photo.jpg".to_owned())]
        );

        let report = run(&source, &pool, &opts(false)).await.expect("import");
        assert_eq!(report.users, 2, "{report:?}");
        assert_eq!(
            report.posts, 3,
            "post, draft and page; no revision or attachment"
        );
        assert_eq!(report.terms, 3, "two categories and a tag; no menu");
        assert_eq!(
            report.comments, 2,
            "spam, pending and pingback comments are left out"
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let (post_id, published_at): (i64, Option<chrono::DateTime<chrono::Utc>>) =
            sqlx::query_as("SELECT id, published_at FROM posts WHERE slug = 'hello-world'")
                .fetch_one(&pool)
                .await
                .expect("post");
        assert_eq!(
            published_at,
            Some(chrono::Utc.with_ymd_and_hms(2024, 5, 4, 10, 30, 0).unwrap())
        );
        let kept = vyasa_db::repo::imported_sources::ImportedSourcesRepo::new(pool.clone());
        assert_eq!(
            kept.addresses_of(post_id).await.expect("addresses"),
            [
                "https://old.example.com/2024/05/hello-world/",
                "https://old.example.com/?p=3"
            ]
        );
        let about = "https://old.example.com/about/".to_owned();
        let found = kept
            .posts_at(&[about.clone(), "https://old.example.com/about".into()])
            .await
            .expect("lookup");
        assert_eq!(found.len(), 1, "exact addresses only: {found:?}");
        assert_eq!(found[0].0, about);
        let draft_slug: String = sqlx::query_scalar(
            "SELECT slug FROM posts WHERE title = 'A draft' AND status = 'draft'",
        )
        .fetch_one(&pool)
        .await
        .expect("draft");
        assert_eq!(draft_slug, "wp-12");

        let mut slugs: Vec<String> = sqlx::query_scalar(
            "SELECT t.slug FROM term_relationships pt JOIN terms t ON t.id = pt.term_id
             WHERE pt.post_id = $1",
        )
        .bind(post_id)
        .fetch_all(&pool)
        .await
        .expect("terms");
        slugs.sort();
        assert_eq!(slugs, vec!["news", "rust"]);

        let reply: (Option<i64>, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
            "SELECT parent_id, created_at FROM comments WHERE content = 'Thanks, Bob.'",
        )
        .fetch_one(&pool)
        .await
        .expect("reply");
        let parent: i64 =
            sqlx::query_scalar("SELECT id FROM comments WHERE content = 'Nice post.'")
                .fetch_one(&pool)
                .await
                .expect("parent");
        assert_eq!(reply.0, Some(parent));
        assert_eq!(
            reply.1,
            chrono::Utc.with_ymd_and_hms(2024, 5, 6, 7, 0, 0).unwrap()
        );

        // A reply whose parent was imported by an earlier run still threads.
        sqlx::query("DELETE FROM comments WHERE content = 'Thanks, Bob.'")
            .execute(&pool)
            .await
            .expect("drop the reply");
        let rerun = run(&source, &pool, &opts(false)).await.expect("rerun");
        assert_eq!((rerun.posts, rerun.comments), (0, 1), "{rerun:?}");
        let parent_again: Option<i64> =
            sqlx::query_scalar("SELECT parent_id FROM comments WHERE content = 'Thanks, Bob.'")
                .fetch_one(&pool)
                .await
                .expect("reply again");
        assert_eq!(parent_again, Some(parent));
        pool.close().await;
    }

    #[tokio::test]
    async fn a_media_url_that_is_not_https_is_refused_before_anything_is_written() {
        let db = TestDb::new().await;
        let pool = db.pool().clone();
        seed_admin(&pool).await;
        let mut o = opts(false);
        o.media_url = Some("http://old.example.com/wp-content/uploads".into());
        assert!(run(&fixture(), &pool, &o).await.is_err());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM posts")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(count, 0);
        pool.close().await;
    }

    #[test]
    fn random_passwords_are_64_hex_characters_and_differ() {
        let a = super::random_password();
        let b = super::random_password();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_ne!(a, b);
    }
}
