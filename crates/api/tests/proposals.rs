//! The review queue: a proposal writes nothing until a person accepts it,
//! accept refuses a moved base, reject keeps the reason.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use sqlx::PgPool;
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

struct Site {
    db: TestDb,
    server: TestServer,
    admin: String,
}

impl Site {
    async fn start() -> Self {
        let db = TestDb::new().await;
        let user = seed_user(db.pool(), Role::Admin).await;
        let server = TestServer::start(common::BIN, &db);
        let admin = login_cookie(server.base(), &user.email, &user.password);
        Self { db, server, admin }
    }

    fn send(&self, cookie: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let request =
            ureq::request(method, &format!("{}{path}", self.server.base())).set("Cookie", cookie);
        let response = match body {
            Some(body) => request.send_json(body),
            None => request.call(),
        };
        let response = match response {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(err) => panic!("{method} {path}: {err}"),
        };
        let status = response.status();
        (status, response.into_json().unwrap_or(Value::Null))
    }

    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.send(&self.admin, method, path, body);
        assert!(status < 300, "{method} {path}: {status} {value}");
        value
    }

    fn post(&self, title: &str) -> i64 {
        let content = json!({"schema_version":1,"blocks":[
            {"kind":"paragraph","attrs":{"text":"as written"}}]});
        let post = self.ok(
            "POST",
            "/api/v1/posts",
            Some(json!({"title": title, "content": content})),
        );
        post["id"].as_i64().unwrap()
    }

    fn term(&self, name: &str) -> i64 {
        let term = self.ok(
            "POST",
            "/api/v1/terms",
            Some(json!({"taxonomy": "category", "name": name})),
        );
        term["id"].as_i64().unwrap()
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "every caller passes a `json!` literal"
    )]
    fn propose(&self, target: Value, change: Value) -> i64 {
        let mut body = json!({"task_kind": "writing", "summary": "Better words", "change": change});
        body.as_object_mut()
            .unwrap()
            .extend(target.as_object().unwrap().clone());
        let proposal = self.ok("POST", "/api/v1/proposals", Some(body));
        assert_eq!(proposal["status"], "pending");
        proposal["id"].as_i64().unwrap()
    }

    fn decide(&self, id: i64, action: &str, body: Value) -> (u16, Value) {
        self.send(
            &self.admin,
            "POST",
            &format!("/api/v1/proposals/{id}/{action}"),
            Some(body),
        )
    }

    fn accept(&self, id: i64) -> u16 {
        self.decide(id, "accept", json!({})).0
    }

    fn status_of(&self, id: i64) -> Value {
        self.ok("GET", &format!("/api/v1/proposals/{id}"), None)["proposal"]["status"].clone()
    }
}

fn post_target(id: i64) -> Value {
    json!({"target_kind": "post", "target_id": id})
}

fn term_target(id: i64) -> Value {
    json!({"target_kind": "term", "target_id": id})
}

fn option_target(key: &str) -> Value {
    json!({"target_kind": "option", "target_key": key})
}

/// Every row of the tables content lives in, as text.
async fn content(pool: &PgPool) -> Vec<String> {
    let mut rows = Vec::new();
    for table in ["posts", "terms", "options", "post_revisions"] {
        let mut found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT t::text FROM {table} t ORDER BY 1"
        )))
        .fetch_all(pool)
        .await
        .expect(table);
        rows.append(&mut found);
    }
    rows
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_but_accept_writes_content() {
    let site = Site::start().await;
    let post = site.post("Original");
    let term = site.term("News");
    let before = content(site.db.pool()).await;

    let proposals = [
        site.propose(
            post_target(post),
            json!({"title": "Proposed", "excerpt": "Short",
                   "content": {"schema_version":1,"blocks":[
                       {"kind":"paragraph","attrs":{"text":"proposed"}}]}}),
        ),
        site.propose(term_target(term), json!({"name": "Updates"})),
        site.propose(
            option_target("site_title"),
            json!({"value": "Proposed site"}),
        ),
    ];
    site.ok("GET", "/api/v1/proposals", None);
    for id in proposals {
        site.ok("GET", &format!("/api/v1/proposals/{id}"), None);
    }
    assert_eq!(content(site.db.pool()).await, before, "proposing wrote");

    for id in proposals {
        let (status, rejected) = site.decide(id, "reject", json!({"reason": "Not our voice"}));
        assert_eq!(status, 200, "{rejected}");
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["reject_reason"], "Not our voice");
        assert_eq!(site.accept(id), 409, "a rejected proposal was accepted");
    }
    assert_eq!(content(site.db.pool()).await, before, "rejecting wrote");
    let kept = site.ok("GET", "/api/v1/proposals?status=rejected", None);
    assert_eq!(kept["proposals"].as_array().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn accept_writes_once_and_refuses_a_moved_base() {
    let site = Site::start().await;

    // Post: applied once.
    let post = site.post("Original");
    let id = site.propose(post_target(post), json!({"title": "Proposed"}));
    let (status, accepted) = site.decide(id, "accept", json!({}));
    assert_eq!(status, 200, "{accepted}");
    assert_eq!(accepted["proposal"]["status"], "accepted");
    assert_eq!(accepted["current"]["title"], "Proposed");
    assert_eq!(site.accept(id), 409);

    // Post: edited since.
    let id = site.propose(post_target(post), json!({"title": "Stale"}));
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{post}"),
        Some(json!({"excerpt": "edited by hand"})),
    );
    let before = content(site.db.pool()).await;
    let seen = site.ok("GET", &format!("/api/v1/proposals/{id}"), None);
    assert_eq!(seen["moved"], true);
    assert_eq!(site.accept(id), 409);
    assert_eq!(content(site.db.pool()).await, before);
    assert_eq!(site.status_of(id), "pending");

    // Term.
    let term = site.term("News");
    let good = site.propose(term_target(term), json!({"name": "Updates"}));
    let stale = site.propose(term_target(term), json!({"name": "Stale"}));
    assert_eq!(site.accept(good), 200);
    assert_eq!(site.accept(stale), 409);
    let now = site.ok("GET", &format!("/api/v1/terms/{term}"), None);
    assert_eq!(now["name"], "Updates");

    // Option, first stored by the accept.
    let good = site.propose(option_target("site_title"), json!({"value": "Accepted"}));
    let stale = site.propose(option_target("site_title"), json!({"value": "Stale"}));
    assert_eq!(site.accept(good), 200);
    assert_eq!(site.accept(stale), 409);
    let seen = site.ok("GET", &format!("/api/v1/proposals/{stale}"), None);
    assert_eq!(seen["current"]["value"], "Accepted");
}

/// The guard is checked in the write's own transaction: a base that moved,
/// or a proposal decided meanwhile, rolls the write back.
#[tokio::test(flavor = "multi_thread")]
async fn a_guarded_write_checks_again_inside_its_transaction() {
    use vyasa_db::repo::{ContentProposalsRepo, OptionsRepo, ProposalGuard};

    let site = Site::start().await;
    let id = site.propose(option_target("site_title"), json!({"value": "Proposed"}));
    let repo = ContentProposalsRepo::new(site.db.pool().clone());
    let row = repo.get(id).await.expect("proposal");
    let by = row.created_by.expect("creator");
    let options = OptionsRepo::new(site.db.pool().clone());
    let value = json!("Proposed");
    let mut guard = ProposalGuard {
        proposal_id: id,
        base: "moved".to_owned(),
        decided_by: by,
    };
    let before = content(site.db.pool()).await;
    assert!(options
        .set_for_proposal("site_title", &value, &guard)
        .await
        .is_err());
    assert_eq!(repo.get(id).await.expect("proposal").status, "pending");

    repo.reject(id, "no", by).await.expect("reject");
    guard.base = row.proposal_base;
    assert!(options
        .set_for_proposal("site_title", &value, &guard)
        .await
        .is_err());
    assert_eq!(content(site.db.pool()).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_asks_for_the_rights_of_the_write() {
    let site = Site::start().await;
    let post = site.post("The admin's");
    let term = site.term("News");
    let on_post = site.propose(post_target(post), json!({"title": "Proposed"}));
    let on_term = site.propose(term_target(term), json!({"name": "Updates"}));
    let on_option = site.propose(option_target("site_title"), json!({"value": "x"}));

    let author = seed_user(site.db.pool(), Role::Author).await;
    let author = login_cookie(site.server.base(), &author.email, &author.password);
    let before = content(site.db.pool()).await;
    for id in [on_post, on_term, on_option] {
        for (method, path) in [
            ("GET", format!("/api/v1/proposals/{id}")),
            ("POST", format!("/api/v1/proposals/{id}/accept")),
            ("POST", format!("/api/v1/proposals/{id}/reject")),
        ] {
            let body = (method == "POST").then(|| json!({"reason": "no"}));
            let (status, value) = site.send(&author, method, &path, body);
            assert_eq!(status, 403, "{method} {path}: {value}");
        }
    }
    let (status, queue) = site.send(&author, "GET", "/api/v1/proposals", None);
    assert_eq!(status, 200);
    assert_eq!(queue["proposals"], json!([]));
    assert_eq!(content(site.db.pool()).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_the_target_cannot_take_is_refused() {
    let site = Site::start().await;
    let post = site.post("Original");
    for (target, change) in [
        (post_target(post), json!({})),
        (post_target(post), json!({"status": "published"})),
        (
            post_target(post),
            json!({"content": {"schema_version": 1, "blocks": [{}]}}),
        ),
        (
            option_target("site_url"),
            json!({"value": "https://example.com"}),
        ),
        (option_target("no_such_option"), json!({"value": 1})),
        (option_target("smtp_password"), json!({"value": "secret"})),
        (
            option_target("registration_enabled"),
            json!({"value": true}),
        ),
        (post_target(post), json!({"title": "  "})),
        (post_target(post), json!({"slug": "!!!"})),
    ] {
        let mut body = json!({"task_kind": "seo", "summary": "s", "change": change});
        body.as_object_mut()
            .unwrap()
            .extend(target.as_object().unwrap().clone());
        let (status, value) = site.send(&site.admin, "POST", "/api/v1/proposals", Some(body));
        assert!((400..500).contains(&status), "{status} {value}");
    }
    let id = site.propose(post_target(post), json!({"title": "Fine"}));
    let (status, _) = site.decide(id, "reject", json!({"reason": "  "}));
    assert!((400..500).contains(&status));
    assert_eq!(site.status_of(id), "pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_option_is_audited_like_a_direct_write() {
    let site = Site::start().await;
    let id = site.propose(option_target("site_title"), json!({"value": "Accepted"}));
    let written = "SELECT count(*) FROM audit_log WHERE action = 'options.write'";
    let before: i64 = sqlx::query_scalar(written)
        .fetch_one(site.db.pool())
        .await
        .expect("audit rows");
    assert_eq!(site.accept(id), 200);
    // The audit record is written in the background.
    for _ in 0..100 {
        let now: i64 = sqlx::query_scalar(written)
            .fetch_one(site.db.pool())
            .await
            .expect("audit rows");
        if now > before {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("accepting an option left no audit record");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_editor_can_still_reject_the_proposal_of_a_deleted_post() {
    let site = Site::start().await;
    let post = site.post("Gone soon");
    let id = site.propose(post_target(post), json!({"title": "Proposed"}));
    sqlx::query("DELETE FROM posts WHERE id = $1")
        .bind(post)
        .execute(site.db.pool())
        .await
        .expect("delete");
    let editor = seed_user(site.db.pool(), Role::Editor).await;
    let editor = login_cookie(site.server.base(), &editor.email, &editor.password);
    let (status, rejected) = site.send(
        &editor,
        "POST",
        &format!("/api/v1/proposals/{id}/reject"),
        Some(json!({"reason": "Post is gone"})),
    );
    assert_eq!(status, 200, "{rejected}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_demo_refuses_to_accept_a_protected_option() {
    let db = TestDb::new().await;
    let user = seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_DEMO__ENABLED", "true")
        .env("VYASA_DEMO__EMAIL", &user.email)
        .env("VYASA_DEMO__PASSWORD", common::PASSWORD)
        .start();
    let admin = login_cookie(server.base(), &user.email, &user.password);
    let site = Site { db, server, admin };
    // A pending proposal for a key that has since become protected: such a
    // key cannot be proposed, so the row is pointed at it.
    let id = site.propose(option_target("site_title"), json!({"value": "Elsewhere"}));
    sqlx::query("UPDATE content_proposals SET target_key = 'site_url' WHERE id = $1")
        .bind(id)
        .execute(site.db.pool())
        .await
        .expect("retarget");
    assert_eq!(site.accept(id), 403);
    assert_eq!(site.status_of(id), "pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn accept_refuses_a_key_that_can_no_longer_be_proposed() {
    let site = Site::start().await;
    // Valid for `site_url` too, so only the shape check can refuse it.
    let id = site.propose(
        option_target("site_title"),
        json!({"value": "https://elsewhere.example"}),
    );
    sqlx::query("UPDATE content_proposals SET target_key = 'site_url' WHERE id = $1")
        .bind(id)
        .execute(site.db.pool())
        .await
        .expect("retarget");
    assert_eq!(site.accept(id), 400);
    assert_eq!(site.status_of(id), "pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guarded_post_or_term_write_rolls_back() {
    use vyasa_db::repo::{
        ContentProposalsRepo, PostUpdate, PostsRepo, ProposalGuard, TermUpdate, TermsRepo,
    };

    let site = Site::start().await;
    let post = site.post("Original");
    let term = site.term("News");
    let on_post = site.propose(post_target(post), json!({"title": "Proposed"}));
    let on_term = site.propose(term_target(term), json!({"name": "Updates"}));
    let repo = ContentProposalsRepo::new(site.db.pool().clone());
    let posts = PostsRepo::new(site.db.pool().clone());
    let terms = TermsRepo::new(site.db.pool().clone());
    let update = PostUpdate {
        id: post,
        status: None,
        slug: None,
        title: Some("Proposed".to_owned()),
        content: None,
        excerpt: None,
        parent_id: None,
        position: None,
        meta: None,
        fields: None,
        clear_schedule: false,
        scheduled_for: None,
        password_hash: None,
        term_ids: None,
        expect_status: None,
        touch_updated_at: true,
        layout: None,
    };
    let rename = TermUpdate {
        name: Some("Updates"),
        slug: None,
        meta: None,
    };
    let before = content(site.db.pool()).await;

    for (id, is_post) in [(on_post, true), (on_term, false)] {
        let row = repo.get(id).await.expect("proposal");
        let by = row.created_by.expect("creator");
        let mut guard = ProposalGuard {
            proposal_id: id,
            base: "moved".to_owned(),
            decided_by: by,
        };
        for decided in [false, true] {
            if decided {
                repo.reject(id, "no", by).await.expect("reject");
                guard.base.clone_from(&row.proposal_base);
            }
            let refused = if is_post {
                posts.update_guarded(&update, Some(&guard)).await.is_err()
            } else {
                terms
                    .update_guarded(term, &rename, None, Some(&guard))
                    .await
                    .is_err()
            };
            assert!(refused, "proposal {id}, decided: {decided}");
            assert_eq!(content(site.db.pool()).await, before);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn accept_refuses_a_new_address_once_the_type_is_a_tree() {
    let site = Site::start().await;
    site.ok(
        "POST",
        "/api/v1/content-types",
        Some(json!({"slug": "guide", "singular": "Guide", "plural": "Guides"})),
    );
    let guide = site.ok(
        "POST",
        "/api/v1/posts",
        Some(json!({"type": "guide", "title": "Setup",
                    "content": {"schema_version":1,"blocks":[]}})),
    );
    let guide = guide["id"].as_i64().unwrap();
    let id = site.propose(post_target(guide), json!({"slug": "install"}));
    site.ok(
        "PUT",
        "/api/v1/content-types/guide",
        Some(json!({"hierarchical": true})),
    );
    let before = content(site.db.pool()).await;
    let (status, value) = site.decide(id, "accept", json!({}));
    assert_eq!(status, 400, "{value}");
    assert_eq!(content(site.db.pool()).await, before);
    assert_eq!(site.status_of(id), "pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_refuses_field_values_the_type_cannot_take() {
    let site = Site::start().await;
    site.ok(
        "POST",
        "/api/v1/content-types",
        Some(json!({"slug": "guide", "singular": "Guide", "plural": "Guides"})),
    );
    site.ok(
        "POST",
        "/api/v1/content-types/guide/fields",
        Some(json!({"key": "minutes", "label": "Minutes", "kind": "number"})),
    );
    let guide = site.ok(
        "POST",
        "/api/v1/posts",
        Some(json!({"type": "guide", "title": "Setup",
                    "content": {"schema_version":1,"blocks":[]}})),
    );
    let guide = guide["id"].as_i64().unwrap();
    for fields in [json!([1]), json!({"minutes": "soon"}), json!({"nope": 1})] {
        let mut body = json!({"task_kind": "writing", "summary": "s",
                              "change": {"fields": fields}});
        body.as_object_mut()
            .unwrap()
            .extend(post_target(guide).as_object().unwrap().clone());
        let (status, value) = site.send(&site.admin, "POST", "/api/v1/proposals", Some(body));
        assert_eq!(status, 400, "{fields}: {value}");
    }
    let id = site.propose(post_target(guide), json!({"fields": {"minutes": 5}}));
    assert_eq!(site.accept(id), 200);
}
