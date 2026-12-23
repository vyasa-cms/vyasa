//! Polling against loopback servers and a real database.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use vyasa_testkit::TestDb;

use super::*;

const ITEM: &str = "<item><title>One</title><link>https://example.com/one</link></item>";

fn rss(items: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>T</title>\
         <link>https://example.com/</link><description>D</description>{items}</channel></rss>"
    )
}

/// A loopback server that gives one answer per connection, repeating the
/// last, and keeps the requests it saw.
struct Server {
    address: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// Each answer is a head (status line and headers) and a body.
    async fn start(answers: Vec<(String, String)>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = format!("http://{}/feed.xml", listener.local_addr().expect("addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            let mut answers = answers.into_iter().peekable();
            let mut current = answers.next().expect("one answer");
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.ends_with(b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                seen.lock()
                    .expect("lock")
                    .push(String::from_utf8_lossy(&request).to_lowercase());
                let (head, body) = &current;
                let answer = format!(
                    "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
                if let Some(next) = answers.next() {
                    current = next;
                }
            }
        });
        Self { address, requests }
    }

    async fn one(head: &str, body: &str) -> Self {
        Self::start(vec![(head.to_owned(), body.to_owned())]).await
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("lock").clone()
    }
}

/// Watches an address `add_source` would refuse.
async fn watch(repo: &NewsroomFeedsRepo, id: i64, kind: &str, url: &str) {
    repo.insert_source(&NewFeedSource {
        id,
        kind,
        name: "Test",
        url,
        poll_minutes: 60,
    })
    .await
    .expect("insert");
}

async fn make_due(pool: &PgPool) {
    sqlx::query("UPDATE newsroom_feed_sources SET next_poll_at = now() - interval '1 second'")
        .execute(pool)
        .await
        .expect("due");
}

async fn error_of(repo: &NewsroomFeedsRepo, id: i64) -> String {
    let row = repo.source(id).await.expect("read").expect("source");
    row.last_error.unwrap_or_default()
}

#[tokio::test]
async fn new_links_wait_as_suggestions_and_never_come_twice() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    let two = format!("{ITEM}<item><title>Two</title><link>https://example.com/two</link></item>");
    let server = Server::start(vec![
        ("200 OK".into(), rss(ITEM)),
        ("200 OK".into(), rss(&two)),
    ])
    .await;
    watch(&repo, 1, "feed", &server.address).await;
    let fetcher = Fetcher::for_tests();

    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 1);
    // Not due again yet.
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 0);
    assert_eq!(server.requests().len(), 1);

    let waiting = repo.suggestions("suggested", 10).await.expect("list");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].canonical_url, "https://example.com/one");
    assert_eq!(waiting[0].source_id, Some(1));
    assert_eq!(waiting[0].decided_at, None);

    // A dismissed link stays dismissed when the feed brings it again.
    sqlx::query(
        "INSERT INTO users (id, email, username, display_name, password_hash, role)
         VALUES (7, 'm@example.com', 'm', 'M', 'x', 'editor')",
    )
    .execute(&pool)
    .await
    .expect("user");
    let id = waiting[0].id;
    assert!(repo.decide_suggestion(id, false, 7).await.expect("decide"));
    assert!(!repo.decide_suggestion(id, true, 7).await.expect("decide"));
    make_due(&pool).await;
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 1);
    let waiting = repo.suggestions("suggested", 10).await.expect("list");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].title, "Two");
    let dismissed = repo.suggestions("dismissed", 10).await.expect("list");
    assert_eq!(dismissed[0].decided_by, Some(7));
}

#[tokio::test]
async fn an_unchanged_feed_is_asked_for_conditionally() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    let server = Server::start(vec![
        (
            "200 OK\r\nETag: \"v1\"\r\nLast-Modified: Sat, 19 Dec 2026 10:00:00 GMT".into(),
            rss(ITEM),
        ),
        ("304 Not Modified".into(), String::new()),
    ])
    .await;
    watch(&repo, 1, "feed", &server.address).await;
    let fetcher = Fetcher::for_tests();

    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 1);
    make_due(&pool).await;
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 0);

    let requests = server.requests();
    assert!(!requests[0].contains("if-none-match"));
    assert!(requests[1].contains("if-none-match: \"v1\""));
    assert!(requests[1].contains("if-modified-since: sat, 19 dec 2026 10:00:00 gmt"));
    let row = repo.source(1).await.expect("read").expect("source");
    assert_eq!(row.etag.as_deref(), Some("\"v1\""));
    assert_eq!((row.failures, row.last_error), (0, None));
}

#[tokio::test]
async fn private_addresses_are_never_opened() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    let inside = Server::one("200 OK", &rss(ITEM)).await;
    let by_name = inside.address.replace("127.0.0.1", "localhost");
    watch(&repo, 1, "feed", &inside.address).await;
    watch(&repo, 2, "feed", &by_name).await;

    let fetcher = Fetcher::new().expect("fetcher");
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 0);
    assert_eq!(error_of(&repo, 1).await, "the address is not public");
    let error = error_of(&repo, 2).await;
    assert!(error.contains("non-public"), "{error}");
    assert!(inside.requests().is_empty());

    // A public feed that redirects inside gets no further either.
    let outside = Server::one(&format!("302 Found\r\nLocation: {}", inside.address), "").await;
    watch(&repo, 3, "feed", &outside.address).await;
    let fetcher = Fetcher::for_tests();
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 0);
    let error = error_of(&repo, 3).await;
    assert!(
        error.contains("redirect to a non-public address"),
        "{error}"
    );
    assert_eq!(outside.requests().len(), 1);
    assert!(inside.requests().is_empty());
}

#[tokio::test]
async fn a_failing_feed_waits_longer_and_does_not_stop_the_others() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    let broken = Server::one("500 Internal Server Error", "").await;
    let huge = Server::one("200 OK", &"x".repeat(MAX_BODY + 1)).await;
    let page = Server::one("200 OK", "<html><body>hi</body></html>").await;
    let good = Server::one("200 OK", &rss(ITEM)).await;
    for (id, server) in [(1, &broken), (2, &huge), (3, &page), (4, &good)] {
        watch(&repo, id, "feed", &server.address).await;
    }
    let fetcher = Fetcher::for_tests();
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 1);
    assert_eq!(error_of(&repo, 1).await, "HTTP 500");
    assert_eq!(error_of(&repo, 2).await, "larger than 2 MB");
    assert!(error_of(&repo, 3).await.starts_with("not a readable feed"));

    // One hour between polls: two after one failure, a day at most.
    // The two times read the clock microseconds apart, so round.
    let wait = |row: FeedSourceRow| {
        let wait = row.next_poll_at - row.finished_at.expect("finished");
        (wait.num_seconds() + 30) / 60
    };
    let row = repo.source(1).await.expect("read").expect("source");
    assert_eq!((row.failures, wait(row)), (1, 120));
    sqlx::query("UPDATE newsroom_feed_sources SET failures = 40 WHERE id = 1")
        .execute(&pool)
        .await
        .expect("age");
    make_due(&pool).await;
    poll_due_once(&pool, &fetcher).await.expect("poll");
    let row = repo.source(1).await.expect("read").expect("source");
    assert_eq!((row.failures, wait(row)), (41, 1440));
}

#[tokio::test]
async fn links_that_cannot_be_stored_do_not_stop_the_others() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    sqlx::query("ALTER TABLE newsroom_feed_suggestions ADD CHECK (title <> 'One')")
        .execute(&pool)
        .await
        .expect("constraint");
    let refused = Server::one("200 OK\r\nETag: \"v1\"", &rss(ITEM)).await;
    let two = "<item><title>Two</title><link>https://example.com/two</link></item>";
    let good = Server::one("200 OK", &rss(two)).await;
    watch(&repo, 1, "feed", &refused.address).await;
    watch(&repo, 2, "feed", &good.address).await;

    let fetcher = Fetcher::for_tests();
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 1);
    let row = repo.source(1).await.expect("read").expect("source");
    assert_eq!(row.failures, 1);
    assert_eq!(
        row.last_error.as_deref(),
        Some("the links could not be stored")
    );
    // Asked for in full next time.
    assert_eq!(row.etag, None);
}

#[tokio::test]
async fn an_ordinary_feed_cannot_redirect_to_the_arxiv_api() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    let fetcher = Fetcher::for_tests();
    // The last two spell the same host differently.
    let hosts = ["export.arxiv.org", "export.arxiv.org.", "Export.arXiv.org"];
    for (id, host) in (1..).zip(hosts) {
        let head = format!("302 Found\r\nLocation: https://{host}/api/query?a=1");
        let server = Server::one(&head, "").await;
        watch(&repo, id, "feed", &server.address).await;
        assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 0);
        let error = error_of(&repo, id).await;
        assert!(
            error.contains("redirect to arXiv's API refused"),
            "{host}: {error}"
        );
    }
}

#[tokio::test]
async fn a_row_whose_address_does_not_fit_its_kind_is_not_fetched() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    let server = Server::one("200 OK", &rss(ITEM)).await;
    // Rows that `add_source` would have refused.
    watch(&repo, 1, "arxiv", &server.address).await;
    let releases = format!("{}?b=1", server.address);
    watch(&repo, 2, "github_releases", &releases).await;
    let api = "https://export.arxiv.org/api/query?a=1";
    watch(&repo, 3, "feed", api).await;
    watch(&repo, 4, "feed", &api.replace(".org", ".org.")).await;

    let fetcher = Fetcher::for_tests();
    assert_eq!(poll_due_once(&pool, &fetcher).await.expect("poll"), 0);
    for id in 1..=4 {
        assert_eq!(
            error_of(&repo, id).await,
            "the address does not fit the kind of feed",
            "{id}"
        );
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn arxiv_is_asked_one_query_at_a_time() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    for id in 1..=2 {
        let url = format!("https://export.arxiv.org/api/query?start={id}");
        watch(&repo, id, "arxiv", &url).await;
    }
    watch(&repo, 3, "feed", "https://example.com/feed.xml").await;

    let first = repo.claim_due().await.expect("claim").expect("due");
    assert_eq!(first.kind, "arxiv");
    // The other arXiv source waits; an ordinary feed does not.
    let next = repo.claim_due().await.expect("claim").expect("due");
    assert_eq!(next.id, 3);
    assert_eq!(repo.claim_due().await.expect("claim"), None);

    // Still open after three seconds: still waiting.
    let started = |seconds: i32| {
        sqlx::query(
            "UPDATE newsroom_feed_sources SET claimed_at = now() - make_interval(secs => $2)
             WHERE id = $1",
        )
        .bind(first.id)
        .bind(f64::from(seconds))
    };
    started(5).execute(&pool).await.expect("age");
    assert_eq!(repo.claim_due().await.expect("claim"), None);

    // Finished, and three seconds have passed.
    let open = repo.source(first.id).await.expect("read").expect("source");
    repo.record_unchanged(&open).await.expect("finish");
    let second = repo.claim_due().await.expect("claim").expect("due");
    assert_eq!(second.kind, "arxiv");
    assert_ne!(second.id, first.id);
}

#[tokio::test]
async fn an_overtaken_claim_stores_nothing() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let repo = NewsroomFeedsRepo::new(pool.clone());
    watch(&repo, 1, "feed", "https://example.com/feed.xml").await;
    let late = repo.claim_due().await.expect("claim").expect("due");
    make_due(&pool).await;
    let current = repo.claim_due().await.expect("claim").expect("due");
    assert_eq!(late.id, current.id);

    let item = NewFeedSuggestion {
        id: 1,
        canonical_url: "https://example.com/one".to_owned(),
        canonical_url_hash: "0".repeat(64),
        title: "One".to_owned(),
        summary: String::new(),
        author: String::new(),
        published_at: None,
    };
    let items = [item];
    let store = |claim| repo.record_items(claim, Some("\"new\""), None, &items);
    assert_eq!(store(&late).await.expect("late"), 0);
    repo.record_failure(&late, "late").await.expect("late");
    repo.record_unchanged(&late).await.expect("late");
    let row = repo.source(1).await.expect("read").expect("source");
    assert_eq!(row, current);
    assert_eq!(
        repo.suggestions("suggested", 10).await.expect("list"),
        vec![]
    );

    assert_eq!(store(&current).await.expect("in time"), 1);
}

#[tokio::test]
async fn callers_at_the_same_time_get_different_sources() {
    let db = TestDb::new().await;
    let repo = NewsroomFeedsRepo::new(db.pool().clone());
    for id in 1..=2 {
        let url = format!("https://example.com/{id}.xml");
        watch(&repo, id, "feed", &url).await;
        let url = format!("https://export.arxiv.org/api/query?start={id}");
        watch(&repo, id + 2, "arxiv", &url).await;
    }
    let (a, b, c, d) = tokio::join!(
        repo.claim_due(),
        repo.claim_due(),
        repo.claim_due(),
        repo.claim_due()
    );
    let claimed: Vec<_> = [a, b, c, d]
        .into_iter()
        .filter_map(|claim| claim.expect("claim"))
        .collect();
    // Both feeds once, and one of the two arXiv queries.
    let mut feeds: Vec<_> = claimed
        .iter()
        .filter(|source| source.kind == "feed")
        .map(|source| source.id)
        .collect();
    feeds.sort_unstable();
    assert_eq!(feeds, [1, 2]);
    assert_eq!(claimed.len(), 3);
}

#[tokio::test]
async fn a_source_is_checked_before_it_is_watched() {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    let releases = "https://github.com/example/tool/releases.atom";
    for (kind, name, url, minutes) in [
        (FeedKind::Feed, "", "https://example.com/feed", 60),
        (FeedKind::Feed, "x", "https://example.com/feed", 14),
        (FeedKind::Feed, "x", "https://example.com/feed", 1441),
        (FeedKind::Feed, "x", "feed.xml", 60),
        (FeedKind::Feed, "x", "file:///etc/passwd", 60),
        (FeedKind::Feed, "x", "http://127.0.0.1/feed", 60),
        (FeedKind::Feed, "x", "http://169.254.169.254/latest", 60),
        (FeedKind::Feed, "x", "https://user:pw@example.com/feed", 60),
        (
            FeedKind::Feed,
            "x",
            "https://export.arxiv.org/api/query?a=1",
            60,
        ),
        (
            FeedKind::Feed,
            "x",
            "https://export.arxiv.org./api/query?a=1",
            60,
        ),
        (FeedKind::Arxiv, "x", "https://example.com/api/query", 60),
        (
            FeedKind::Arxiv,
            "x",
            "https://export.arxiv.org:8443/api/query?a=1",
            60,
        ),
        (
            FeedKind::Arxiv,
            "x",
            "http://export.arxiv.org/api/query",
            60,
        ),
        (
            FeedKind::GithubReleases,
            "x",
            "https://github.com/example/tool",
            60,
        ),
        (
            FeedKind::GithubReleases,
            "x",
            "https://github.com//tool/releases.atom",
            60,
        ),
    ] {
        let refused = add_source(&pool, kind, name, url, minutes).await;
        assert!(
            matches!(refused, Err(AppError::Validation { .. })),
            "{name} {url} {minutes}: {refused:?}"
        );
    }
    let id = add_source(&pool, FeedKind::GithubReleases, " Tool ", releases, 60)
        .await
        .expect("add");
    let again = add_source(&pool, FeedKind::GithubReleases, "Tool", releases, 60).await;
    assert!(matches!(again, Err(AppError::Conflict { .. })), "{again:?}");
    let row = NewsroomFeedsRepo::new(pool)
        .source(id)
        .await
        .expect("read")
        .expect("source");
    assert_eq!(
        (row.name.as_str(), row.kind.as_str()),
        ("Tool", "github_releases")
    );
}
