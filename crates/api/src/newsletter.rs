//! The newsletter digest: publishing an entry emails confirmed
//! subscribers — one plain email per post, each carrying its own
//! unsubscribe link.
//!
//! Gated twice: the `newsletter_enabled` option defaults to off (a
//! publish must never surprise-email anyone), and without a `site_url`
//! there are no working links to send, so nothing goes out.

use vyasa_core::events::{self, Event};

use crate::state::AppState;

/// Watches the bus; every publish fans out at most once.
pub fn spawn(state: &AppState) {
    let state = state.clone();
    let mut rx = events::subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Event::Published(p)) => send_digest(&state, p.post_id).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            }
        }
    });
}

async fn send_digest(state: &AppState, post_id: i64) {
    let enabled = state
        .options
        .get("newsletter_enabled")
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return;
    }
    let Ok(base) = state.options_service.site_url().await else {
        return;
    };
    if base.is_empty() {
        return;
    }
    let Ok(post) = state.posts.get(post_id).await else {
        return;
    };
    // Only entries a subscriber could currently open (status checked against
    // a delayed event after an unpublish or trash).
    if post.status != vyasa_db::content_models::PostStatus::Published
        || post.password_hash.is_some()
        || !crate::policy::publicly_openable(&state.plugin_surface, &state.pool, post.post_type)
            .await
    {
        return;
    }
    let subscribers = match state.audience.confirmed().await {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!("newsletter: could not list subscribers: {err}");
            return;
        }
    };
    if subscribers.is_empty() {
        return;
    }
    let site = state
        .options_service
        .site_identity()
        .await
        .map(|i| i.title)
        .ok()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| base.clone());
    let path = crate::permalinks::path(state, &post).await;
    let text = vyasa_core::notify::NewsletterText::of(
        &site,
        &post.title,
        post.excerpt.as_deref().unwrap_or(""),
        &post.meta,
    );
    let mailer = vyasa_core::notify::EmailService::new(state.pool.clone());
    let mut queued = 0usize;
    for sub in &subscribers {
        let ctx = serde_json::json!({
            "site": site,
            "post_title": post.title,
            "subject": text.subject,
            "preview": text.preview,
            "summary": text.summary,
            "url": format!("{base}{path}"),
            "unsubscribe_url":
                format!("{base}/newsletter/unsubscribe?token={}", sub.token),
        });
        match mailer.queue(&sub.email, "newsletter_post", &ctx).await {
            Ok(_) => queued += 1,
            Err(err) => tracing::warn!("newsletter: queue to one address failed: {err}"),
        }
    }
    if queued > 0 {
        state.publisher_notify.notify_one();
        tracing::info!(post_id, queued, "newsletter: digest queued");
    }
}

#[cfg(test)]
mod tests {
    use super::send_digest;
    use vyasa_core::post::CreatePost;
    use vyasa_core::BlockDocument;
    use vyasa_db::content_models::{PostStatus, PostType};

    #[tokio::test]
    async fn trashed_post_queues_no_digest_when_published_event_runs_late() {
        let db = vyasa_testkit::TestDb::new().await;
        let users = vyasa_db::repo::UsersRepo::new(db.pool().clone());
        let pw = vyasa_core::user::password::hash_password("pw-secret-1").unwrap();
        let author = users
            .insert(&vyasa_db::repo::NewUser {
                id: 98_201,
                email: "news@example.test",
                username: "newsauthor",
                display_name: "News Author",
                password_hash: Some(&pw),
                role: vyasa_db::models::Role::Author,
                bio: "",
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO subscribers (id, email, status, token, confirmed_at)
             VALUES (98202, 'sub@example.test', 'confirmed', 'tok-98202', now())",
        )
        .execute(db.pool())
        .await
        .unwrap();

        let state = crate::authz::tests::test_state(&db);
        state
            .options
            .set("newsletter_enabled", &serde_json::json!(true))
            .await
            .unwrap();
        state
            .options
            .set("site_url", &serde_json::json!("https://example.com"))
            .await
            .unwrap();

        let trashed = state
            .posts
            .create(CreatePost {
                post_type: PostType::Post,
                status: PostStatus::Published,
                title: "Withdrawn Post".to_owned(),
                slug: Some("withdrawn-post".to_owned()),
                content: BlockDocument::new(Vec::new()),
                excerpt: Some("Gone before send".to_owned()),
                author_id: author.id,
                parent_id: None,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: None,
                position: None,
            })
            .await
            .unwrap();
        state.posts.trash(trashed.id).await.unwrap();

        send_digest(&state, trashed.id).await;
        let payloads: Vec<String> = sqlx::query_scalar("SELECT payload::text FROM jobs")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert!(payloads.is_empty(), "expected no mail queued: {payloads:?}");

        let live = state
            .posts
            .create(CreatePost {
                post_type: PostType::Post,
                status: PostStatus::Published,
                title: "Live Post".to_owned(),
                slug: Some("live-post".to_owned()),
                content: BlockDocument::new(Vec::new()),
                excerpt: Some("Still live".to_owned()),
                author_id: author.id,
                parent_id: None,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: None,
                position: None,
            })
            .await
            .unwrap();

        send_digest(&state, live.id).await;
        let payloads: Vec<String> = sqlx::query_scalar("SELECT payload::text FROM jobs")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(payloads.len(), 1, "{payloads:?}");
        assert!(payloads[0].contains("Live Post"), "{payloads:?}");
        assert!(!payloads[0].contains("Withdrawn Post"), "{payloads:?}");
        assert!(payloads[0].contains("Still live"), "{payloads:?}");

        // The author's own words replace the title line and the excerpt.
        sqlx::query("UPDATE posts SET meta = $2 WHERE id = $1")
            .bind(live.id)
            .bind(serde_json::json!({
                "newsletter_subject": "My subject",
                "newsletter_preview": "My preview",
                "newsletter_summary": "My summary",
            }))
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("DELETE FROM jobs")
            .execute(db.pool())
            .await
            .unwrap();
        send_digest(&state, live.id).await;
        let (subject, body): (String, String) =
            sqlx::query_as("SELECT payload->>'subject', payload->>'body' FROM jobs")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(subject, "My subject");
        assert!(
            body.starts_with("My preview\n\nLive Post\n\nMy summary\n\n"),
            "{body}"
        );
        assert!(!body.contains("Still live"), "{body}");
    }
}
