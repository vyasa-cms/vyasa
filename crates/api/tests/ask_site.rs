//! "Ask this site" through the server, with a local stand-in for the model:
//! who may ask, what the model is shown, what it may cost, and what is kept.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::stub::{answer, busy, load, refused, slow, stub, without_usage, Script, MODEL};
use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use sqlx::Row as _;
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

/// The server believes the forwarding headers of a proxy on this machine.
const PROXY: (&str, &str) = ("VYASA_TRUSTED_PROXIES", "127.0.0.1,::1");

struct Site {
    db: TestDb,
    server: TestServer,
    admin: String,
    script: Script,
    calls: Arc<Mutex<Vec<Value>>>,
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn outcome(&self) -> &str {
        assert_eq!(self.status, 200, "{}", self.body);
        self.body["outcome"].as_str().unwrap()
    }

    fn results(&self) -> Vec<&str> {
        let results = self.body["results"].as_array().unwrap();
        results
            .iter()
            .map(|r| r["title"].as_str().unwrap())
            .collect()
    }
}

impl Site {
    /// A server with one model, one public page, and asking open to editors.
    async fn open(env: &[(&str, &str)]) -> Self {
        let site = Self::start(env, MODEL).await;
        site.option("ask_site", &json!("editors"));
        site
    }

    async fn start(env: &[(&str, &str)], model: &str) -> Self {
        Self::start_logging(env, model, None).await
    }

    async fn start_logging(env: &[(&str, &str)], model: &str, log: Option<&Path>) -> Self {
        let (url, script, calls) = stub().await;
        let db = TestDb::new().await;
        let user = seed_user(db.pool(), Role::Admin).await;
        let mut server = TestServer::builder(common::BIN, &db)
            .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys");
        for (key, value) in env {
            server = server.env(key, *value);
        }
        if let Some(path) = log {
            server = server.log_file(path);
        }
        let server = server.start();
        let admin = login_cookie(server.base(), &user.email, &user.password);
        let site = Self {
            db,
            server,
            admin,
            script,
            calls,
        };
        site.ok(
            "PUT",
            "/api/v1/ai/providers/anthropic",
            &json!({"api_key": "sk-ant-test-0000", "base_url": format!("{url}/v1")}),
        );
        site.ok(
            "POST",
            "/api/v1/ai/models",
            &json!({"provider": "anthropic", "kind": "text", "model": model}),
        );
        site.page("Opening hours", "The bakery opens at seven.", "published");
        site.wait_for_search("bakery", 1);
        site
    }

    fn ok(&self, method: &str, path: &str, body: &Value) -> Value {
        let response = ureq::request(method, &format!("{}{path}", self.server.base()))
            .set("Cookie", &self.admin)
            .send_json(body);
        match response {
            Ok(response) => response.into_json().unwrap_or(Value::Null),
            Err(ureq::Error::Status(status, response)) => {
                panic!("{method} {path}: {status} {:?}", response.into_string())
            }
            Err(err) => panic!("{method} {path}: {err}"),
        }
    }

    fn option(&self, key: &str, value: &Value) {
        self.ok("PUT", &format!("/api/v1/options/{key}"), value);
    }

    fn page(&self, title: &str, text: &str, status: &str) -> i64 {
        let content = json!({
            "schema_version": 1,
            "blocks": [{"kind": "paragraph", "attrs": {"text": text}}],
        });
        let page = self.ok(
            "POST",
            "/api/v1/posts",
            &json!({"type": "page", "title": title, "content": content, "status": status}),
        );
        page["id"].as_i64().unwrap()
    }

    /// The search index follows the writes: waits until `word` has `n` hits.
    fn wait_for_search(&self, word: &str, n: usize) {
        until("the search index", || {
            let hits: Value = ureq::get(&format!("{}/api/v1/search?q={word}", self.server.base()))
                .call()
                .unwrap()
                .into_json()
                .unwrap();
            hits["hits"].as_array().unwrap().len() == n
        });
    }

    /// Asks as the administrator.
    fn ask(&self, question: &str) -> Reply {
        self.ask_with(question, &[("Cookie", &self.admin)])
    }

    /// Asks as the administrator, through a proxy that names `address`.
    fn ask_from(&self, address: &str, question: &str) -> Reply {
        let headers = [
            ("Cookie", self.admin.as_str()),
            ("X-Forwarded-For", address),
        ];
        self.ask_with(question, &headers)
    }

    fn ask_with(&self, question: &str, headers: &[(&str, &str)]) -> Reply {
        let mut request = ureq::post(&format!("{}/api/v1/ask", self.server.base()));
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let response = match request.send_json(json!({"question": question})) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(err) => panic!("ask: {err}"),
        };
        let headers = response
            .headers_names()
            .into_iter()
            .map(|name| {
                let value = response.header(&name).unwrap_or_default().to_owned();
                (name, value)
            })
            .collect();
        Reply {
            status: response.status(),
            headers,
            body: response.into_json().unwrap_or(Value::Null),
        }
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    async fn spend(&self, id: i64, purpose: &str, cost: f64, before_midnight: bool) {
        sqlx::query(
            "INSERT INTO ai_logs (id, provider, model, purpose, cost_usd, created_at)
             VALUES ($1, 'anthropic', 'm', $2, $3,
                     CASE WHEN $4 THEN date_trunc('day', now(), 'UTC') - interval '1 second'
                          ELSE now() END)",
        )
        .bind(id)
        .bind(purpose)
        .bind(cost)
        .bind(before_midnight)
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    async fn rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM ai_logs WHERE purpose = 'ask_site'")
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The model answers from the first page it was shown.
fn from_page_one(text: &str) -> String {
    answer(
        None,
        &[("t1", "answer", json!({"text": text, "pages": [1]}))],
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_names_its_pages_and_its_cost_is_recorded() {
    let site = Site::open(&[]).await;
    load(&site.script, vec![from_page_one("It opens at seven.")]);
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "answered", "{}", reply.body);
    assert_eq!(reply.body["text"], "It opens at seven.");
    let page = json!([{"title": "Opening hours", "path": "/opening-hours"}]);
    assert_eq!(reply.body["links"], page);
    assert_eq!(reply.body["results"], page);
    assert_eq!(site.calls(), 1);
    // Written before the answer is sent.
    let row = sqlx::query(
        "SELECT prompt_tokens, completion_tokens, cost_usd FROM ai_logs WHERE purpose = 'ask_site'",
    )
    .fetch_one(site.db.pool())
    .await
    .unwrap();
    assert_eq!((row.get::<i32, _>(0), row.get::<i32, _>(1)), (12, 5));
    assert!(row.get::<f64, _>(2) > 0.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn off_by_default_and_404() {
    let site = Site::start(&[], MODEL).await;
    assert_eq!(site.ask("When does the bakery open?").status, 404);
    // Nor does a bad body say that there is a route here.
    let url = format!("{}/api/v1/ask", site.server.base());
    let bad_body = || match ureq::post(&url).send_string("not JSON") {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response.status(),
        Err(err) => panic!("ask: {err}"),
    };
    assert_eq!(bad_body(), 404);

    // Open to editors: not to a visitor, and not to a subscriber.
    site.option("ask_site", &json!("editors"));
    assert_eq!(site.ask_with("When?", &[]).status, 404);
    assert_eq!(bad_body(), 404);
    let user = seed_user(site.db.pool(), Role::Subscriber).await;
    let subscriber = login_cookie(site.server.base(), &user.email, &user.password);
    let reply = site.ask_with("When?", &[("Cookie", &subscriber)]);
    assert_eq!(reply.status, 404);
    assert_eq!(site.calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_editor_gets_the_same_pages_as_a_visitor() {
    let site = Site::open(&[]).await;
    let draft = site.page("Bakery plans", "The bakery moves to Quillfeather.", "draft");
    let question = "Where does the bakery move?";
    load(&site.script, vec![from_page_one("I cannot tell.")]);
    let reply = site.ask(question);
    assert_eq!(reply.results(), ["Opening hours"]);
    assert_eq!(site.calls(), 1);
    let sent = json!(*site.calls.lock().unwrap()).to_string();
    assert!(sent.contains("opens at seven"), "{sent}");
    assert!(!sent.contains("Quillfeather"), "{sent}");
    assert!(!sent.contains("Bakery plans"), "{sent}");

    // The same page, once a visitor can open it.
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{draft}"),
        &json!({"status": "published"}),
    );
    site.wait_for_search("bakery", 2);
    load(&site.script, vec![from_page_one("To Quillfeather.")]);
    site.ask(question);
    let sent = site.calls.lock().unwrap().last().unwrap().to_string();
    assert!(sent.contains("Quillfeather"), "{sent}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_cookie_is_set() {
    let site = Site::open(&[]).await;
    load(&site.script, vec![from_page_one("At seven.")]);
    let answered = site.ask("When does the bakery open?");
    assert_eq!(answered.outcome(), "answered");
    let refused = site.ask("");
    assert_eq!(refused.status, 400);
    let closed = site.ask_with("When?", &[]);
    assert_eq!(closed.status, 404);
    for reply in [answered, refused, closed] {
        assert_eq!(reply.header("set-cookie"), None);
        assert_eq!(reply.header("cache-control"), Some("no-store"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_has_1_to_500_characters() {
    let site = Site::open(&[PROXY]).await;
    for question in ["", "  \n ", &"é".repeat(501)] {
        assert_eq!(site.ask_from("198.51.100.1", question).status, 400);
    }
    assert_eq!(site.calls(), 0);
    load(&site.script, vec![from_page_one("At seven.")]);
    let reply = site.ask_from("198.51.100.1", &format!("bakery {}", "é".repeat(493)));
    assert_eq!(reply.status, 200, "{}", reply.body);
    // The body itself is bounded too.
    let reply = site.ask_from("198.51.100.2", &"a".repeat(9_000));
    assert_eq!(reply.status, 413);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_sites_origin_is_refused() {
    let site = Site::open(&[]).await;
    for origin in ["https://example.com", "null"] {
        let headers = [("Cookie", site.admin.as_str()), ("Origin", origin)];
        assert_eq!(site.ask_with("When?", &headers).status, 403, "{origin}");
    }
    // An API key has no session cookie, so only this route looks at its origin.
    let key = site.ok(
        "POST",
        "/api/v1/api-keys",
        &json!({"name": "asks", "capabilities": ["edit_posts"]}),
    );
    let bearer = format!("Bearer {}", key["key"].as_str().unwrap());
    for origin in ["https://example.com", "null"] {
        let headers = [("Authorization", bearer.as_str()), ("Origin", origin)];
        assert_eq!(
            site.ask_with("When?", &headers).status,
            403,
            "key, {origin}"
        );
    }
    assert_eq!(site.calls(), 0);
    let allowed = site.ask_with("zzyzx", &[("Authorization", bearer.as_str())]);
    assert_eq!(allowed.status, 200, "the key itself may ask");
    load(&site.script, vec![from_page_one("At seven.")]);
    let headers = [
        ("Cookie", site.admin.as_str()),
        ("Origin", site.server.base()),
    ];
    let reply = site.ask_with("When does the bakery open?", &headers);
    assert_eq!(reply.outcome(), "answered");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_without_origin_is_still_limited() {
    let site = Site::open(&[]).await;
    let own = [
        ("Cookie", site.admin.as_str()),
        ("Origin", site.server.base()),
    ];
    // Both kinds count for the one address.
    for i in 0..5 {
        let reply = if i % 2 == 0 {
            site.ask("bakery")
        } else {
            site.ask_with("bakery", &own)
        };
        assert_eq!(reply.status, 200, "question {i}");
    }
    assert_eq!(site.ask("bakery").status, 429);
    assert_eq!(site.ask_with("bakery", &own).status, 429);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sixth_question_in_a_minute_is_429() {
    let site = Site::open(&[PROXY]).await;
    for i in 0..5 {
        let reply = site.ask_from("198.51.100.1", "bakery");
        assert_eq!(reply.status, 200, "question {i}");
    }
    let calls = site.calls();
    let sixth = site.ask_from("198.51.100.1", "bakery");
    assert_eq!(sixth.status, 429);
    let wait: u64 = sixth.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    assert_eq!(sixth.header("cache-control"), Some("no-store"));
    assert_eq!(site.calls(), calls);
    assert_eq!(site.ask_from("198.51.100.2", "bakery").status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_header_from_a_stranger_does_not_reset_the_limit() {
    let site = Site::open(&[]).await;
    let mut last = 0;
    for i in 0..6 {
        let headers = [
            ("Cookie", site.admin.clone()),
            ("X-Forwarded-For", format!("198.51.100.{i}")),
            ("CF-Connecting-IP", format!("203.0.113.{i}")),
        ];
        let headers = headers
            .each_ref()
            .map(|(name, value)| (*name, value.as_str()));
        last = site.ask_with("bakery", &headers).status;
    }
    assert_eq!(last, 429);
}

#[tokio::test(flavor = "multi_thread")]
async fn past_the_daily_cap_no_model_is_called_and_results_come() {
    let site = Site::open(&[]).await;
    // What other work cost does not count.
    site.spend(1, "writing", 5.0, false).await;
    load(&site.script, vec![from_page_one("At seven.")]);
    assert_eq!(site.ask("When does the bakery open?").outcome(), "answered");

    site.spend(2, "ask_site", 1.0, false).await;
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable");
    assert_eq!(
        reply.body["text"],
        "Answers are paused for now. These pages may help."
    );
    assert_eq!(reply.results(), ["Opening hours"]);
    assert_eq!(reply.body["links"], json!([]));
    assert_eq!(site.calls(), 1);

    // The site's own cap replaces the default; zero means no answers.
    site.option("ask_site_day_cap_usd", &json!(3));
    load(&site.script, vec![from_page_one("At seven.")]);
    assert_eq!(site.ask("When does the bakery open?").outcome(), "answered");
    site.option("ask_site_day_cap_usd", &json!(0));
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable");
    assert_eq!(site.calls(), 2);
}

/// The provider may charge for a call it answered with an error, so the call
/// counts at the most it can have cost.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_without_usage_is_in_the_days_spending() {
    let site = Site::open(&[]).await;
    load(&site.script, vec![refused("not today")]);
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable", "{}", reply.body);
    assert_eq!(site.calls(), 1);
    let rows =
        sqlx::query("SELECT prompt_tokens, cost_usd FROM ai_logs WHERE purpose = 'ask_site'")
            .fetch_all(site.db.pool())
            .await
            .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<i32, _>(0), 50_000);
    assert!(rows[0].get::<f64, _>(1) > 0.0);
}

/// A gateway may answer well and leave `usage` out. Read as zeros, such
/// answers would cost nothing and the cap would never close.
#[tokio::test(flavor = "multi_thread")]
async fn answers_without_usage_reach_the_daily_cap() {
    let site = Site::open(&[]).await;
    site.option("ask_site_day_cap_usd", &json!(0.01));
    load(
        &site.script,
        vec![
            without_usage(&from_page_one("At seven.")),
            from_page_one("At seven."),
        ],
    );
    assert_eq!(site.ask("When does the bakery open?").outcome(), "answered");
    let tokens: Vec<i32> =
        sqlx::query_scalar("SELECT prompt_tokens FROM ai_logs WHERE purpose = 'ask_site'")
            .fetch_all(site.db.pool())
            .await
            .unwrap();
    assert_eq!(tokens, [50_000]);

    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable", "{}", reply.body);
    assert_eq!(site.calls(), 1);
}

/// Each attempt may be charged for, so none is made that is not counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_provider_is_not_asked_again_uncounted() {
    let site = Site::open(&[]).await;
    load(&site.script, vec![busy(), busy(), busy(), busy(), busy()]);
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable", "{}", reply.body);
    assert_eq!(i64::try_from(site.calls()).unwrap(), site.rows().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_that_is_no_question_counts_for_the_limit() {
    let site = Site::open(&[]).await;
    let send = || {
        let sent = ureq::post(&format!("{}/api/v1/ask", site.server.base()))
            .set("Cookie", &site.admin)
            .set("Content-Type", "application/json")
            .send_string("{");
        match sent {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response.status(),
            Err(err) => panic!("ask: {err}"),
        }
    };
    for i in 0..5 {
        assert_eq!(send(), 400, "body {i}");
    }
    assert_eq!(send(), 429);
    assert_eq!(site.ask("bakery").status, 429);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_answers_until_the_cost_of_the_last_one_is_written() {
    let site = Site::open(&[]).await;
    sqlx::query("ALTER TABLE ai_logs ADD CONSTRAINT refuses CHECK (false) NOT VALID")
        .execute(site.db.pool())
        .await
        .unwrap();
    load(&site.script, vec![from_page_one("At seven.")]);
    assert_eq!(site.ask("When does the bakery open?").outcome(), "answered");
    assert_eq!(site.rows().await, 0);

    // Its cost is not in the day's sum, so nothing more is spent.
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable");
    assert_eq!(reply.results(), ["Opening hours"]);
    assert_eq!(site.calls(), 1);

    sqlx::query("ALTER TABLE ai_logs DROP CONSTRAINT refuses")
        .execute(site.db.pool())
        .await
        .unwrap();
    load(&site.script, vec![from_page_one("At seven.")]);
    assert_eq!(site.ask("When does the bakery open?").outcome(), "answered");
    assert_eq!(site.rows().await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_monthly_cap_holds_too() {
    let site = Site::open(&[]).await;
    site.option("ai_month_cap_usd", &json!(2));
    site.spend(1, "writing", 2.0, false).await;
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable");
    assert_eq!(reply.results(), ["Opening hours"]);
    assert_eq!(site.calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cap_opens_again_on_the_next_day() {
    let site = Site::open(&[]).await;
    site.spend(1, "ask_site", 50.0, true).await;
    load(&site.script, vec![from_page_one("At seven.")]);
    assert_eq!(site.ask("When does the bakery open?").outcome(), "answered");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_without_a_price_does_not_run() {
    let site = Site::start(&[], "a-model-nobody-priced").await;
    site.option("ask_site", &json!("editors"));
    load(&site.script, vec![from_page_one("At seven.")]);
    let reply = site.ask("When does the bakery open?");
    assert_eq!(reply.outcome(), "unavailable");
    assert_eq!(
        reply.body["text"],
        "There is no answer right now. These pages may help."
    );
    assert_eq!(reply.results(), ["Opening hours"]);
    assert_eq!(site.calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fifth_run_at_once_gets_results() {
    let site = Site::open(&[]).await;
    let scripted = slow(3_000, &from_page_one("At seven."));
    load(&site.script, vec![scripted; 4]);
    std::thread::scope(|scope| {
        let first: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| site.ask("When does the bakery open?")))
            .collect();
        until("four runs", || site.calls() == 4);
        let fifth = site.ask("When does the bakery open?");
        assert_eq!(fifth.outcome(), "unavailable");
        assert_eq!(fifth.results(), ["Opening hours"]);
        assert_eq!(site.calls(), 4);
        for reply in first {
            assert_eq!(reply.join().unwrap().outcome(), "answered");
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_gives_its_place_back() {
    let site = Site::open(&[PROXY]).await;
    let scripted = slow(3_000, &from_page_one("At seven."));
    load(&site.script, vec![scripted; 4]);
    let host = site.server.base().strip_prefix("http://").unwrap();
    let body = json!({"question": "When does the bakery open?"}).to_string();
    let left: Vec<_> = (0..4)
        .map(|_| {
            let mut socket = std::net::TcpStream::connect(host).unwrap();
            write!(
                socket,
                "POST /api/v1/ask HTTP/1.1\r\nHost: {host}\r\nCookie: {}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                site.admin,
                body.len()
            )
            .unwrap();
            socket
        })
        .collect();
    until("four runs", || site.calls() == 4);
    drop(left);
    // The server has seen them leave; the calls are still being billed.
    std::thread::sleep(Duration::from_millis(300));
    let fifth = site.ask_from("198.51.100.5", "When does the bakery open?");
    assert_eq!(fifth.outcome(), "unavailable");
    assert_eq!(site.calls(), 4);

    let deadline = Instant::now() + Duration::from_secs(20);
    while site.rows().await < 4 {
        assert!(Instant::now() < deadline, "usage was not written");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A place is free a moment after its row is written.
    tokio::time::sleep(Duration::from_millis(200)).await;
    load(&site.script, vec![from_page_one("At seven.")]);
    let sixth = site.ask_from("198.51.100.6", "When does the bakery open?");
    assert_eq!(sixth.outcome(), "answered");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_question_is_stored_nowhere() {
    let log = std::env::temp_dir().join(format!("vyasa-ask-{}.log", std::process::id()));
    let site = Site::start_logging(&[("VYASA_LOG__LEVEL", "debug")], MODEL, Some(&log)).await;
    site.option("ask_site", &json!("editors"));
    load(
        &site.script,
        vec![from_page_one("Marmaladeword, at seven.")],
    );
    let reply = site.ask("When does the bakery open, Zanzibarword?");
    assert_eq!(reply.outcome(), "answered", "{}", reply.body);
    // A provider that refuses the call and quotes the question, too.
    load(
        &site.script,
        vec![refused("cannot answer: Is the bakery open, Zanzibarword?")],
    );
    let reply = site.ask("Is the bakery open, Zanzibarword?");
    assert_eq!(reply.outcome(), "unavailable");

    let columns = sqlx::query(
        "SELECT c.table_schema, c.table_name, c.column_name
           FROM information_schema.columns c
           JOIN information_schema.tables t USING (table_schema, table_name)
          WHERE t.table_type = 'BASE TABLE'
            AND c.table_schema NOT IN ('pg_catalog', 'information_schema')",
    )
    .fetch_all(site.db.pool())
    .await
    .unwrap();
    assert!(columns.len() > 100, "{}", columns.len());
    let mut public_page_seen = false;
    for column in &columns {
        let (schema, table, name): (String, String, String) =
            (column.get(0), column.get(1), column.get(2));
        let holds = |word: &'static str| {
            let sql = format!(
                r#"SELECT EXISTS (SELECT 1 FROM "{schema}"."{table}" WHERE "{name}"::text ILIKE '%{word}%')"#
            );
            let pool = site.db.pool();
            async move {
                sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(sql))
                    .fetch_one(pool)
                    .await
                    .unwrap()
            }
        };
        assert!(!holds("zanzibarword").await, "question in {table}.{name}");
        assert!(!holds("marmaladeword").await, "answer in {table}.{name}");
        public_page_seen |= holds("opens at seven").await;
    }
    assert!(public_page_seen, "the search over the tables finds nothing");

    let read = || std::fs::read_to_string(&log).unwrap();
    until("the failed call in the log", || {
        read().contains("AI call failed")
    });
    let lines = read().to_lowercase();
    std::fs::remove_file(&log).unwrap();
    assert!(lines.contains("debug"), "the log has no debug lines");
    for word in ["zanzibarword", "marmaladeword"] {
        let line = lines.lines().find(|line| line.contains(word));
        assert_eq!(line, None, "{word} is in the log");
    }
}
