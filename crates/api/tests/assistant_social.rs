//! The social assistant through the server, with a local stand-in for the
//! model: a request becomes a job, the job an agent run, and the run a set
//! of drafts on the request. The post is never written, no change to it is
//! proposed and nothing is sent.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use common::assistant::Site;
use common::stub::{answer, load, vyasa_step};
use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use vyasa_db::models::Role;

/// A site that knows its own address.
async fn start() -> Site {
    let site = Site::start(true, "social").await;
    site.ok(
        "PUT",
        "/api/v1/options/site_url",
        Some(json!("https://kitchen.example")),
    );
    site
}

fn address(site: &Site, post: i64) -> String {
    let slug = site.read(post)["slug"].as_str().unwrap().to_owned();
    format!("https://kitchen.example/post/{slug}")
}

/// A set that passes every check on [`Site::post`].
fn good(address: &str) -> Value {
    let body = "Heat the oven to 230 degrees and bake the loaf in a covered pot for 35 minutes. \
                Then take the lid off and bake it for 10 minutes more, so the crust turns dark. \
                Let the bread cool for 2 hours before you cut it, because a warm loaf is still \
                soft inside and tears under the knife.";
    json!({
        "x": format!("Bake a loaf in a covered pot for 35 minutes. {address}"),
        "linkedin": format!("{body}\n\n{address}"),
        "newsletter": {
            "subject": "How long to bake a loaf",
            "preview": "Oven heat, time in the pot, and why the bread has to cool.",
            "summary": body
        },
        "card": {"title": "How long to bake a loaf", "label": "Bread"}
    })
}

fn one_save(drafts: &Value) -> Vec<String> {
    vec![
        vyasa_step("save_drafts", drafts, ""),
        vyasa_step("done", &json!({}), "Done."),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn the_run_leaves_the_post_unchanged() {
    let site = start().await;
    let post = site.post();
    let (before, read) = (site.read(post), site.read_hash(post));
    let address = address(&site, post);
    load(&site.script, one_save(&good(&address)));
    let request = site.run(post);
    assert_eq!(request["status"], "done", "{request}");
    assert_eq!(request["note"], Value::Null, "{request}");
    assert_eq!(request["proposal_id"], Value::Null, "{request}");
    assert_eq!(
        request["result"],
        json!({"drafts": good(&address), "left": [], "address": address})
    );

    assert_eq!(site.read(post), before, "the post was written");
    assert_eq!(site.read_hash(post), read);
    assert_eq!(site.count("content_proposals").await, 0);
    let other_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind <> 'ai_social'")
        .fetch_one(site.db.pool())
        .await
        .unwrap();
    assert_eq!(other_jobs, 0, "the run queued something, such as an email");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_the_post_does_not_support_is_left_out_and_named() {
    let site = start().await;
    let post = site.post();
    let address = address(&site, post);
    let mut drafts = good(&address);
    drafts["newsletter"]["subject"] = json!("Bake a loaf in 99 minutes");
    load(&site.script, one_save(&drafts));
    let request = site.run(post);
    assert_eq!(request["status"], "done", "{request}");
    let result = &request["result"];
    assert_eq!(result["drafts"]["newsletter"]["subject"], "");
    assert_eq!(result["drafts"]["x"], drafts["x"]);
    let left = result["left"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{result}");
    assert_eq!(left[0]["part"], "newsletter.subject");
    assert!(left[0]["why"].as_str().unwrap().contains("99"), "{result}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_saves_nothing_says_so_and_keeps_no_result() {
    let site = start().await;
    let post = site.post();
    load(
        &site.script,
        vec![vyasa_step("done", &json!({}), "Nothing to write.")],
    );
    let request = site.run(post);
    assert_eq!(request["result"], Value::Null, "{request}");
    let note = request["note"].as_str().unwrap();
    assert!(!note.is_empty(), "{request}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_run_follows_the_sites_harness_option() {
    let site = start().await;
    site.ok("PUT", "/api/v1/options/ai_harness", Some(json!("sarathi")));
    let post = site.post();
    let drafts = good(&address(&site, post));
    load(
        &site.script,
        vec![
            answer(None, &[("t1", "save_drafts", drafts.clone())]),
            answer(Some("Done."), &[]),
        ],
    );
    let request = site.run(post);
    assert_eq!(request["status"], "done", "{request}");
    assert_eq!(request["result"]["drafts"], drafts);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_no_run_could_answer_is_refused_before_any_model_call() {
    // No address yet: a text away from the site would have no link.
    let site = Site::start(true, "social").await;
    let post = site.post();
    let (status, body) = site.ask(&site.admin, post, &site.read_hash(post));
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains("address"), "{body}");

    site.ok(
        "PUT",
        "/api/v1/options/site_url",
        Some(json!("https://kitchen.example")),
    );
    let empty = site.post_of(&json!([common::assistant::para(" ")]));
    let (status, body) = site.ask(&site.admin, empty, &site.read_hash(empty));
    assert_eq!(status, 400, "{body}");

    let read = site.read_hash(post);
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{post}"),
        Some(json!({"title": "Flat bread"})),
    );
    let (status, body) = site.ask(&site.admin, post, &read);
    assert_eq!(status, 409, "{body}");
    assert_eq!(site.model_calls(), 0);
    assert_eq!(site.count("assistant_requests").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_changed_during_the_run_gets_no_drafts() {
    let site = start().await;
    let post = site.post();
    load(&site.script, one_save(&good(&address(&site, post))));
    // The stand-in reads its script under this lock, so the first answer
    // waits until the post has changed.
    let held = site.script.lock().unwrap();
    let path = site.queue(post);
    let deadline = Instant::now() + Duration::from_secs(60);
    while site.model_calls() == 0 {
        assert!(Instant::now() < deadline, "the run never called the model");
        std::thread::sleep(Duration::from_millis(100));
    }
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{post}"),
        Some(json!({"title": "Flat bread"})),
    );
    drop(held);
    let request = site.ended(&path);
    assert_eq!(request["status"], "failed", "{request}");
    assert_eq!(request["result"], Value::Null, "{request}");
    let note = request["note"].as_str().unwrap();
    assert!(note.contains("the post changed after you asked"), "{note}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_request_holds_the_post_and_a_second_delivery_changes_nothing() {
    let site = start().await;
    let post = site.post();
    let request = site.stored(post, "social", None, "running").await;
    site.deliver("ai_social", request).await;
    assert_eq!(site.status(request).await, "running");
    let (status, body) = site.ask(&site.admin, post, &site.read_hash(post));
    assert_eq!(status, 409, "{body}");
    assert_eq!(site.model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn someone_who_lost_the_right_to_edit_gets_no_run() {
    let site = start().await;
    let author = seed_user(site.db.pool(), Role::Author).await;
    let post = site.post();
    let request = site.stored(post, "social", Some(author.id), "queued").await;
    site.deliver("ai_social", request).await;
    assert_eq!(site.status(request).await, "failed");
    assert_eq!(site.model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_who_may_not_edit_cannot_ask_or_read_the_drafts() {
    let site = start().await;
    let post = site.post();
    let request = site.stored(post, "social", None, "done").await;
    sqlx::query("UPDATE assistant_requests SET result = $2 WHERE id = $1")
        .bind(request)
        .bind(json!({"drafts": {"x": "only for editors"}}))
        .execute(site.db.pool())
        .await
        .unwrap();
    let path = format!("/api/v1/posts/{post}/assistant/requests/{request}");
    let shown = site.ok("GET", &path, None);
    assert_eq!(shown["result"]["drafts"]["x"], "only for editors");

    let read = site.read_hash(post);
    let author = seed_user(site.db.pool(), Role::Author).await;
    let author = login_cookie(site.server.base(), &author.email, &author.password);
    let (status, body) = site.send(&author, "GET", &path, None);
    assert_eq!(status, 403, "{body}");
    assert!(!body.to_string().contains("only for editors"), "{body}");
    let (status, body) = site.ask(&author, post, &read);
    assert_eq!(status, 403, "{body}");
    assert_eq!(site.count("assistant_requests").await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_route_is_404_with_the_flag_off() {
    let site = Site::start(false, "social").await;
    let post = site.post();
    let (status, body) = site.ask(&site.admin, post, "anything");
    assert_eq!(status, 404, "{body}");
}
