//! The media job kinds, run by the queue's workers with the storage the API
//! process is actually configured with.
//!
//! The jobs crate cannot know which backend holds the bytes — object storage
//! is wired up here, from the config the API reads — so the worker in that
//! crate is only a fallback for a bare runner. This handler claims the kind
//! first and hands the worker the real store.

use std::sync::Arc;

use serde_json::Value;
use vyasa_jobs::JobHandler;

use crate::state::AppState;

/// The job kind this handler owns.
pub const KIND: &str = "media_derivatives";

/// Derivative generation, against the configured backend.
pub struct MediaJobs {
    storage: Arc<dyn vyasa_core::media::StorageBackend>,
    pool: sqlx::PgPool,
    render_cache: Option<Arc<crate::render_cache::RenderCache>>,
}

impl MediaJobs {
    /// Builds the handler in the form the runner takes.
    #[must_use]
    pub fn handler(state: &AppState) -> Arc<dyn JobHandler> {
        Arc::new(Self {
            storage: state.media_storage.clone(),
            pool: state.pool.clone(),
            render_cache: state.render_cache.clone(),
        })
    }
}

impl JobHandler for MediaJobs {
    fn handle<'a>(&'a self, kind: &'a str, payload: Value) -> vyasa_jobs::HandlerFuture<'a> {
        Box::pin(async move {
            if kind != KIND {
                return None;
            }
            let outcome =
                vyasa_jobs::workers::media::handle(&self.pool, self.storage.as_ref(), payload)
                    .await;
            if outcome.is_ok() {
                if let Some(cache) = &self.render_cache {
                    cache.invalidate_theme();
                }
            }
            Some(outcome)
        })
    }
}

/// Several handlers presented to the runner as one.
///
/// The runner takes a single external handler. Rather than widen its
/// signature, the API composes its own: each handler answers `None` for a
/// kind it does not own, so the first `Some` wins and the built-in dispatch
/// only sees what nobody claimed.
pub struct Handlers(pub Vec<Arc<dyn JobHandler>>);

impl JobHandler for Handlers {
    fn handle<'a>(&'a self, kind: &'a str, payload: Value) -> vyasa_jobs::HandlerFuture<'a> {
        Box::pin(async move {
            for handler in &self.0 {
                if let Some(outcome) = handler.handle(kind, payload.clone()).await {
                    return Some(outcome);
                }
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;
    use vyasa_core::media::StorageBackend as _;

    use super::*;

    const PNG_500X300_HEX: &str = "\
        89504e470d0a1a0a0000000d49484452000001f40000012c080000000010d01e14000001da4944415478daed\
        d1010d00000cc230a4e15f15369ebc93b0a67a572c802ee8822ee8822ee8822ee8822ee8822ee8822ee8822e\
        e8820e5dd0055dd0055dd0055dd0055dd0055dd0055dd0055dd0051dbaa00bbaa00bbaa00bbaa00bbaa00bba\
        a00bbaa00bbaa00b3a74411774411774411774411774411774411774411774411774e8822ee8822ee8822ee8\
        822ee8822ee8822ee8822ee8822ee8d02d802ee8822ee8822ee8822ee8822ee8822ee8822ee8822ee8820e5d\
        d0055dd0055dd0055dd0055dd0055dd0055dd0055dd0051dbaa00bbaa00bbaa00bbaa00bbaa00bbaa00bbaa0\
        0bbaa00b3a74411774411774411774411774411774411774411774411774e8822ee8822ee8822ee8822ee882\
        2ee8822ee8822ee8822ee8d02d802ee8822ee8822ee8822ee8822ee8822ee8822ee8822ee8820e5dd0055dd\
        0055dd0055dd0055dd0055dd0055dd0055dd0051dbaa00bbaa00bbaa00bbaa00bbaa00bbaa00bbaa00bbaa00b\
        3a74411774411774411774411774411774411774411774411774e8822ee8822ee8822ee8822ee8822ee8822e\
        e8822ee8822ee8d02d802ee8822ee8822ee8822ee8822ee8822ee8822ee8822ee8820e5dd0055dd0055dd00\
        55dd0055dd0055dd0055dd0055dd0051dbaa00bbaa00bbaa0eb76034085848f795b38c40000000049454e44ae\
        426082";

    fn test_state(db: &vyasa_testkit::TestDb) -> (AppState, tempfile::TempDir) {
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
            cms_import_cleanup: false,
            demo: vyasa_common::config::DemoConfig::default(),
        };
        (AppState::new(cfg, db.pool().clone()), dir)
    }

    async fn get_post(state: &AppState, slug: &str) -> String {
        let app = crate::public::router(state).with_state(state.clone());
        let res = app
            .oneshot(
                Request::get(format!("/post/{slug}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(status, axum::http::StatusCode::OK, "{text}");
        text
    }

    #[tokio::test]
    async fn derivative_job_invalidates_render_cache_only_on_success() {
        let db = vyasa_testkit::TestDb::new().await;
        let users = vyasa_db::repo::UsersRepo::new(db.pool().clone());
        let media_repo = vyasa_db::repo::MediaRepo::new(db.pool().clone());
        let posts_repo = vyasa_db::repo::PostsRepo::new(db.pool().clone());
        let pw = vyasa_core::user::password::hash_password("pw-secret-1").unwrap();
        users
            .insert(&vyasa_db::repo::NewUser {
                id: 98_101,
                email: "mediajob@example.test",
                username: "mediajob",
                display_name: "Media Job",
                password_hash: Some(&pw),
                role: vyasa_db::models::Role::Author,
                bio: "",
            })
            .await
            .unwrap();

        let (state, _dir) = test_state(&db);
        crate::theme_defaults::bootstrap_starters(&state.themes, &state.options, None)
            .await
            .unwrap();
        let png_bytes = hex::decode(PNG_500X300_HEX).unwrap();
        let path = "98102/photo.png";
        state.media_storage.put(path, &png_bytes).await.unwrap();
        let row = media_repo
            .insert(&vyasa_db::repo::NewMedia {
                id: 98_102,
                owner_id: 98_101,
                file_name: "photo.png",
                mime: "image/png",
                byte_size: i64::try_from(png_bytes.len()).unwrap(),
                storage: vyasa_db::content_models::MediaStorage::Local,
                path,
                width: Some(500),
                height: Some(300),
                blurhash: None,
                alt: Some("replaced"),
                caption: None,
                derivatives: serde_json::json!({}),
                sha256: None,
            })
            .await
            .unwrap();

        posts_repo
            .insert(&vyasa_db::repo::NewPost {
                id: 98_103,
                post_type: vyasa_db::content_models::PostType::Post,
                status: vyasa_db::content_models::PostStatus::Published,
                slug: "cached-figure".into(),
                title: "Cached Figure".into(),
                content: serde_json::json!({
                    "schema_version": 1,
                    "blocks": [{"kind": "image", "attrs": {"mediaId": row.id, "alt": "photo"}}]
                }),
                excerpt: None,
                author_id: 98_101,
                parent_id: None,
                meta: serde_json::json!({}),
                published_at: Some(chrono::Utc::now()),
                scheduled_for: None,
                password_hash: None,
                layout: None,
                position: 0,
                path_prefix: None,
            })
            .await
            .unwrap();

        // Render before derivatives exist: cached without srcset/sizes.
        let first = get_post(&state, "cached-figure").await;
        assert!(
            first.contains(&format!("/api/v1/media/{}/raw", row.id)),
            "{first}"
        );
        assert!(!first.contains("srcset="), "{first}");
        assert!(!first.contains("sizes="), "{first}");

        // A failing job leaves the cached page intact.
        let handler = MediaJobs::handler(&state);
        let failed = handler
            .handle(KIND, serde_json::json!({"media_id": 98_999}))
            .await
            .unwrap();
        assert!(failed.is_err());
        let cache = state.render_cache.as_ref().unwrap();
        let before_hits = cache.metrics().hits;
        let still_cached = get_post(&state, "cached-figure").await;
        assert_eq!(cache.metrics().hits, before_hits + 1);
        assert!(!still_cached.contains("srcset="), "{still_cached}");

        // A successful job generates derivatives and invalidates the render cache.
        let ok = handler
            .handle(KIND, serde_json::json!({"media_id": row.id}))
            .await
            .unwrap();
        assert!(ok.is_ok(), "{ok:?}");
        let before_misses = cache.metrics().misses;
        let refreshed = get_post(&state, "cached-figure").await;
        assert_eq!(cache.metrics().misses, before_misses + 1);
        let expected = format!(
            "srcset=\"/api/v1/media/{}/raw?variant=thumb 320w, /api/v1/media/{}/raw 500w\"",
            row.id, row.id
        );
        assert!(refreshed.contains(&expected), "{refreshed}");
        assert!(refreshed.contains("sizes="), "{refreshed}");
    }
}
