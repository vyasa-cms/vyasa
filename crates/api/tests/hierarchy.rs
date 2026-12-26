//! Hierarchical post types over HTTP: REST, GraphQL, public addresses, search
//! scopes, managed entries. Tasks 3 to 6, 10, 12 and 17 add tests here.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    dead_code
)]

mod common;

use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    }
}

fn text(r: ureq::Response) -> String {
    use std::io::Read as _;
    let mut s = String::new();
    r.into_reader()
        .take(8_000_000)
        .read_to_string(&mut s)
        .unwrap();
    s
}

fn json_of(r: ureq::Response) -> Value {
    let body = text(r);
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("not JSON ({e}): {body}"))
}

/// A request with a session cookie and a JSON body; returns status and body.
fn call(method: &str, base: &str, cookie: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let req = ureq::request(method, &format!("{base}{path}")).set("cookie", cookie);
    let resp = http(match body {
        Some(b) => req.send_json(b),
        None => req.call(),
    });
    let status = resp.status();
    let body = text(resp);
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body).unwrap_or(Value::String(body))
    };
    (status, value)
}

fn get_public(base: &str, path: &str) -> (u16, String) {
    let resp = http(ureq::get(&format!("{base}{path}")).call());
    (resp.status(), text(resp))
}

/// An id as text, whether the response carries it as a string or a number
/// (post responses have always carried numbers; the tree surfaces use strings).
fn sid(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn doc(words: &str) -> Value {
    json!({"schema_version": 1, "blocks": [{"kind": "paragraph", "attrs": {"text": words}}]})
}

/// Creates a type and asserts it was created.
fn create_type(base: &str, cookie: &str, slug: &str, singular: &str, plural: &str) {
    let (status, body) = call(
        "POST",
        base,
        cookie,
        "/api/v1/content-types",
        Some(json!({"slug": slug, "singular": singular, "plural": plural})),
    );
    assert_eq!(status, 201, "create type {slug}: {body}");
}

/// Asks `get` until `done` holds or 10 s pass, and returns the last answer. The search index is filled from the
/// event bus, so a write shows up in search a moment after it returns; a fixed sleep was too short under CI load.
fn eventually<T>(done: impl Fn(&T) -> bool, mut get: impl FnMut() -> T) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let got = get();
        if done(&got) || std::time::Instant::now() >= deadline {
            return got;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[tokio::test]
async fn an_administrator_can_make_a_type_hierarchical_and_back() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base();
    let a = common::login_cookie(base, &admin.email, &admin.password);
    let (status, body) = call(
        "POST",
        base,
        &a,
        "/api/v1/content-types",
        Some(
            json!({"slug": "guide", "singular": "Guide", "plural": "Guides", "hierarchical": true}),
        ),
    );
    assert_eq!(status, 201, "{body}");
    let (_, list) = call("GET", base, &a, "/api/v1/content-types", None);
    let guide = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["slug"] == "guide")
        .expect("listed");
    assert_eq!(guide["hierarchical"], true);
    assert_eq!(guide["base"], "guide");
    // A post type that is not hierarchical stays flat.
    create_type(base, &a, "note", "Note", "Notes");
    let (_, list) = call("GET", base, &a, "/api/v1/content-types", None);
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .find(|t| t["slug"] == "note")
            .unwrap()["hierarchical"],
        false
    );
    // Turning it off with nested entries is refused; flat entries are fine.
    let (_, parent) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(
            json!({"type": "guide", "title": "Parent", "status": "published", "content": doc("p")}),
        ),
    );
    let pid = sid(&parent["id"]);
    let (status, child) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(
            json!({"type": "guide", "title": "Child", "status": "published", "parent_id": pid, "content": doc("c")}),
        ),
    );
    assert_eq!(status, 201, "{child}");
    let (status, body) = call(
        "PUT",
        base,
        &a,
        "/api/v1/content-types/guide",
        Some(json!({"hierarchical": false})),
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("parents"),
        "{body}"
    );
}

fn post(base: &str, cookie: &str, ty: &str, title: &str, parent: Option<&str>) -> String {
    let mut body =
        json!({"type": ty, "title": title, "status": "published", "content": doc(title)});
    if let Some(p) = parent {
        body["parent_id"] = json!(p);
    }
    let (status, v) = call("POST", base, cookie, "/api/v1/posts", Some(body));
    assert_eq!(status, 201, "create {title}: {v}");
    sid(&v["id"])
}

async fn site() -> (TestDb, TestServer, String) {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::start(common::BIN, &db);
    let a = common::login_cookie(server.base(), &admin.email, &admin.password);
    let (status, body) = call(
        "POST",
        server.base(),
        &a,
        "/api/v1/content-types",
        Some(
            json!({"slug": "guide", "singular": "Guide", "plural": "Guides", "hierarchical": true}),
        ),
    );
    assert_eq!(status, 201, "{body}");
    (db, server, a)
}

#[tokio::test]
async fn entries_report_position_and_path_and_the_tree_is_in_reading_order() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let guides = post(base, &a, "guide", "Guides", None);
    let install = post(base, &a, "guide", "Install", Some(&guides));
    let intro = post(base, &a, "guide", "Intro", None);
    let (_, one) = call("GET", base, &a, &format!("/api/v1/posts/{install}"), None);
    assert_eq!(one["path"], "guides/install");
    assert_eq!(sid(&one["parent_id"]), guides);
    let (status, tree) = call(
        "GET",
        base,
        &a,
        "/api/v1/post-types/guide/tree?status=all",
        None,
    );
    assert_eq!(status, 200, "{tree}");
    let titles: Vec<_> = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| (n["title"].as_str().unwrap(), n["depth"].as_i64().unwrap()))
        .collect();
    assert_eq!(titles, [("Guides", 1), ("Install", 2), ("Intro", 1)]);
    assert_eq!(tree["nodes"][1]["url"], "/guide/guides/install");
    assert_eq!(tree["nodes"][0]["id"], guides);
    let _ = intro;
}

#[tokio::test]
async fn the_public_tree_shows_only_published_readable_entries() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let pub_id = post(base, &a, "guide", "Public", None);
    let (_, draft) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(json!({"type": "guide", "title": "Draft", "status": "draft", "content": doc("d")})),
    );
    let _ = (pub_id, draft);
    let resp = http(ureq::get(&format!("{base}/api/v1/post-types/guide/tree")).call());
    assert_eq!(resp.status(), 200);
    let tree = json_of(resp);
    let titles: Vec<_> = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["title"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(titles, ["Public"]);
    // `status=all` needs a session that edits posts.
    let resp = http(ureq::get(&format!("{base}/api/v1/post-types/guide/tree?status=all")).call());
    assert_eq!(resp.status(), 403);
    // A type that is not hierarchical has no tree.
    let (status, _) = call("GET", base, &a, "/api/v1/post-types/post/tree", None);
    assert_eq!(status, 400);
}

#[tokio::test]
async fn put_parent_and_position_move_an_entry_and_null_makes_it_a_root() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let x = post(base, &a, "guide", "X", None);
    let y = post(base, &a, "guide", "Y", None);
    let (status, moved) = call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{y}"),
        Some(json!({"parent_id": x, "position": 5})),
    );
    assert_eq!(status, 200, "{moved}");
    assert_eq!(
        (moved["path"].as_str(), moved["position"].as_i64()),
        (Some("x/y"), Some(5))
    );
    // Omitting parent_id keeps it; null clears it.
    let (_, kept) = call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{y}"),
        Some(json!({"title": "Y2"})),
    );
    assert_eq!(sid(&kept["parent_id"]), x);
    let (_, root) = call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{y}"),
        Some(json!({"parent_id": null})),
    );
    assert_eq!(root["parent_id"], Value::Null);
    assert_eq!(root["path"], "y");
}

#[tokio::test]
async fn the_tree_put_applies_moves_whole_and_a_swap_in_one_request_succeeds() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let p = post(base, &a, "guide", "P", None);
    let q = post(base, &a, "guide", "Q", None);
    let xp = post(base, &a, "guide", "X", Some(&p));
    let xq = post(base, &a, "guide", "X", Some(&q));
    let (status, tree) = call(
        "PUT",
        base,
        &a,
        "/api/v1/post-types/guide/tree",
        Some(
            json!({"moves": [{"id": xp, "parent_id": q, "position": 10}, {"id": xq, "parent_id": p, "position": 10}]}),
        ),
    );
    assert_eq!(status, 200, "{tree}");
    let paths: std::collections::BTreeMap<String, String> = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            (
                n["id"].as_str().unwrap().to_owned(),
                n["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(paths[&xp], "q/x");
    assert_eq!(paths[&xq], "p/x");
    // A loop is a 400 naming the rule, and nothing moves.
    let (status, body) = call(
        "PUT",
        base,
        &a,
        "/api/v1/post-types/guide/tree",
        Some(json!({"moves": [{"id": p, "parent_id": xq, "position": 1}]})),
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("ancestor"),
        "{body}"
    );
    // An id that is not an entry of the type is a 404.
    let (status, _) = call(
        "PUT",
        base,
        &a,
        "/api/v1/post-types/guide/tree",
        Some(json!({"moves": [{"id": "1", "parent_id": null, "position": 1}]})),
    );
    assert_eq!(status, 404);
}

#[tokio::test]
async fn moving_a_published_entry_leaves_a_redirect_from_its_old_address() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let p = post(base, &a, "guide", "P", None);
    let q = post(base, &a, "guide", "Q", None);
    let x = post(base, &a, "guide", "X", Some(&p));
    let (status, _) = call(
        "PUT",
        base,
        &a,
        "/api/v1/post-types/guide/tree",
        Some(json!({"moves": [{"id": x, "parent_id": q, "position": 10}]})),
    );
    assert_eq!(status, 200);
    let (_, redirects) = call("GET", base, &a, "/api/v1/redirects", None);
    let found = redirects
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["from_path"] == "/guide/p/x" && r["to_path"] == "/guide/q/x");
    assert!(found, "{redirects}");
}

#[tokio::test]
async fn editors_without_edit_others_cannot_move_other_peoples_entries() {
    let (db, server, a) = site().await;
    let base = server.base();
    let author = common::seed_user(db.pool(), Role::Author).await;
    let c = common::login_cookie(base, &author.email, &author.password);
    let theirs = post(base, &a, "guide", "Admin's", None);
    let (status, _) = call(
        "PUT",
        base,
        &c,
        "/api/v1/post-types/guide/tree",
        Some(json!({"moves": [{"id": theirs, "parent_id": null, "position": 99}]})),
    );
    assert_eq!(status, 403);
}

#[tokio::test]
async fn export_then_import_keeps_a_hierarchical_tree_with_cousins_and_order() {
    let (source_db, source, a) = site().await;
    let base = source.base();
    let g = post(base, &a, "guide", "Guides", None);
    let api = post(base, &a, "guide", "API", None);
    post(base, &a, "guide", "Install", Some(&g));
    post(base, &a, "guide", "Install", Some(&api));
    // API sorts first by position, not by creation.
    call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{api}"),
        Some(json!({"position": 1})),
    );
    let resp = http(
        ureq::get(&format!("{base}/api/v1/export?format=json"))
            .set("cookie", &a)
            .call(),
    );
    assert_eq!(resp.status(), 200);
    let archive = json_of(resp);
    assert_eq!(archive["content_types"][0]["hierarchical"], true);
    drop(source);
    drop(source_db);

    let target_db = TestDb::new().await;
    let admin = common::seed_user(target_db.pool(), Role::Admin).await;
    let target = TestServer::start(common::BIN, &target_db);
    let base = target.base();
    let t = common::login_cookie(base, &admin.email, &admin.password);
    let (status, report) = call("POST", base, &t, "/api/v1/import", Some(archive));
    assert_eq!(status, 200, "{report}");
    assert!(
        report["warnings"].as_array().unwrap().is_empty(),
        "{report}"
    );
    let (_, tree) = call(
        "GET",
        base,
        &t,
        "/api/v1/post-types/guide/tree?status=all",
        None,
    );
    let paths: Vec<_> = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["api", "api/install", "guides", "guides/install"]);
    assert_eq!(get_public(base, "/guide/api/install").0, 200);
    assert_eq!(get_public(base, "/guide/guides/install").0, 200);
}

#[tokio::test]
async fn graphql_exposes_position_path_parent_children_and_the_tree() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let g = post(base, &a, "guide", "Guides", None);
    let i = post(base, &a, "guide", "Install", Some(&g));
    let (_, draft) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(
            json!({"type": "guide", "title": "Hidden", "status": "draft", "parent_id": g, "content": doc("h")}),
        ),
    );
    let _ = (i, draft);
    let q = json!({"query": format!("{{ post(id: {g}) {{ path position children {{ title path parent {{ title }} }} }}
        postTree(postType: \"guide\") {{ depth parentId post {{ title }} }} }}")});
    let (status, body) = call("POST", base, &a, "/api/graphql", Some(q));
    assert_eq!(status, 200, "{body}");
    let data = &body["data"];
    assert_eq!(data["post"]["path"], "guides");
    let kids = data["post"]["children"].as_array().unwrap();
    assert_eq!(
        kids.len(),
        1,
        "the draft is not a visible child even to its editor: {data}"
    );
    assert_eq!(kids[0]["title"], "Install");
    assert_eq!(kids[0]["parent"]["title"], "Guides");
    let tree: Vec<_> = data["postTree"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            (
                n["post"]["title"].as_str().unwrap(),
                n["depth"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(tree, [("Guides", 1), ("Install", 2)]);
    // Anonymous callers see the same published tree.
    let resp = http(
        ureq::post(&format!("{base}/api/graphql"))
            .send_json(json!({"query": "{ postTree(postType: \"guide\") { post { title } } }"})),
    );
    assert_eq!(
        json_of(resp)["data"]["postTree"].as_array().unwrap().len(),
        2
    );
}

#[tokio::test]
async fn nested_entries_are_served_at_their_paths_and_the_mirror_and_listings_agree() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let g = post(base, &a, "guide", "Guides", None);
    let _i = post(base, &a, "guide", "Install", Some(&g));
    let (s, html) = get_public(base, "/guide/guides/install");
    assert_eq!(s, 200, "{html}");
    assert!(html.contains("Install"));
    let (s, md) = get_public(base, "/guide/guides/install.md");
    assert_eq!(s, 200);
    assert!(md.starts_with("# Install"), "{md}");
    let (s, llms) = get_public(base, "/llms.txt");
    assert_eq!(s, 200);
    assert!(llms.contains("/guide/guides/install.md"), "{llms}");
    let (_, sitemap) = get_public(base, "/sitemap.xml");
    assert!(sitemap.contains("/guide/guides/install"), "{sitemap}");
    let (s, _) = get_public(base, "/guide/install");
    assert_eq!(s, 404, "a nested entry is not at its bare slug");
}

/// The sitemap lists an archive only where one is served: not for a
/// hierarchical type (its address redirects to the first root) and not where
/// a page of the same name takes the address.
#[tokio::test]
async fn the_sitemap_lists_only_archive_addresses_that_serve_an_archive() {
    let (_db, server, a) = site().await;
    let base = server.base();
    create_type(base, &a, "note", "Note", "Notes");
    create_type(base, &a, "memo", "Memo", "Memos");
    post(base, &a, "guide", "Guides", None);
    post(base, &a, "note", "A Note", None);
    post(base, &a, "memo", "A Memo", None);
    let (s, page) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(
            json!({"type": "page", "title": "Memo", "slug": "memo", "status": "draft", "content": doc("m")}),
        ),
    );
    assert_eq!(s, 201, "{page}");

    let (_, sitemap) = get_public(base, "/sitemap.xml");
    let paths: Vec<&str> = sitemap
        .split("<loc>")
        .skip(1)
        .filter_map(|s| s.split("</loc>").next())
        .filter_map(|url| {
            let rest = url.split_once("://")?.1;
            rest.find('/').map(|i| &rest[i..])
        })
        .collect();
    assert!(paths.contains(&"/note"), "{sitemap}");
    assert!(!paths.contains(&"/guide"), "{sitemap}");
    assert!(paths.contains(&"/guide/guides"), "{sitemap}");
    assert!(
        !paths.contains(&"/memo"),
        "a page holds the address: {sitemap}"
    );
    // Every address listed answers itself, with no redirect.
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    for path in paths {
        let status = match agent.get(&format!("{base}{path}")).call() {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r.status(),
            Err(e) => panic!("{e}"),
        };
        assert_eq!(status, 200, "{path}");
    }
}

#[tokio::test]
async fn the_archive_of_a_hierarchical_type_redirects_to_its_first_root_and_search_is_a_redirect() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let first = post(base, &a, "guide", "Zeta first by position", None);
    let _second = post(base, &a, "guide", "Alpha", None);
    // Position decides, not the title: make "Zeta" first.
    call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{first}"),
        Some(json!({"position": 1})),
    );
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let resp = match agent.get(&format!("{base}/guide")).call() {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{e}"),
    };
    assert_eq!(resp.status(), 302);
    assert_eq!(
        resp.header("location"),
        Some("/guide/zeta-first-by-position")
    );
    let resp = match agent
        .get(&format!(
            "{base}/guide/search?q=hello+world&term=doc-version:v2"
        ))
        .call()
    {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{e}"),
    };
    assert_eq!(resp.status(), 302);
    assert_eq!(
        resp.header("location"),
        Some("/search?s=hello%20world&type=guide&term=doc-version%3Av2")
    );
}

#[tokio::test]
async fn a_nested_entry_carries_breadcrumb_structured_data() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let g = post(base, &a, "guide", "Guides", None);
    let api = post(base, &a, "guide", "API", Some(&g));
    let _i = post(base, &a, "guide", "Install", Some(&api));
    let (s, html) = get_public(base, "/guide/guides/api/install");
    assert_eq!(s, 200, "{html}");
    let list: Value = html
        .split("<script type=\"application/ld+json\">")
        .filter_map(|s| s.split("</script>").next())
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|v| v["@type"] == "BreadcrumbList")
        .expect("a BreadcrumbList");
    let items = list["itemListElement"].as_array().expect("items");
    let names: Vec<&str> = items.iter().filter_map(|i| i["name"].as_str()).collect();
    assert_eq!(names, ["Guides", "API", "Install"]);
    assert_eq!(items[2]["position"], 3);
    assert_eq!(items[1]["item"], format!("{base}/guide/guides/api"));

    let (_, top) = get_public(base, "/guide/guides");
    assert!(!top.contains("BreadcrumbList"), "a root entry has no trail");
}

#[tokio::test]
async fn existing_urls_are_unchanged() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base();
    let a = common::login_cookie(base, &admin.email, &admin.password);
    create_type(base, &a, "note", "Note", "Notes");
    post(base, &a, "note", "A Note", None);
    let (_, p) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(json!({"type": "post", "title": "Hello", "status": "published", "content": doc("h")})),
    );
    let _ = p;
    assert_eq!(get_public(base, "/note/a-note").0, 200);
    assert_eq!(
        get_public(base, "/note").0,
        200,
        "a flat type keeps its listing"
    );
    assert_eq!(get_public(base, "/post/hello").0, 200);
    assert_eq!(get_public(base, "/note/a-note.md").0, 200);
}

#[tokio::test]
async fn search_is_scoped_by_type_and_term_on_rest_graphql_and_the_public_page() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let (_, news) = call(
        "POST",
        base,
        &a,
        "/api/v1/terms",
        Some(json!({"taxonomy": "category", "name": "News"})),
    );
    let (_, ref_) = call(
        "POST",
        base,
        &a,
        "/api/v1/terms",
        Some(json!({"taxonomy": "category", "name": "Reference"})),
    );
    let mk = |ty: &str, title: &str, term: &Value| {
        let (s, v) = call(
            "POST",
            base,
            &a,
            "/api/v1/posts",
            Some(json!({"type": ty, "title": title, "status": "published",
            "content": doc("zebra installation notes"), "term_ids": [sid(&term["id"])]})),
        );
        assert_eq!(s, 201, "{v}");
    };
    mk("post", "A post about zebra", &news);
    mk("guide", "Guide zebra news", &news);
    mk("guide", "Guide zebra reference", &ref_);
    let titles = |v: &Value| -> Vec<String> {
        let mut t: Vec<String> = v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["title"].as_str().unwrap().to_owned())
            .collect();
        t.sort();
        t
    };
    // The indexer runs on the event bus: wait for all three.
    let all = eventually(
        |v: &Value| titles(v).len() == 3,
        || call("GET", base, &a, "/api/v1/search?q=zebra", None).1,
    );
    assert_eq!(titles(&all).len(), 3, "{all}");
    let (_, only_guides) = call("GET", base, &a, "/api/v1/search?q=zebra&type=guide", None);
    assert_eq!(
        titles(&only_guides),
        ["Guide zebra news", "Guide zebra reference"]
    );
    let (_, news_guides) = call(
        "GET",
        base,
        &a,
        "/api/v1/search?q=zebra&type=guide&term=category:news",
        None,
    );
    assert_eq!(titles(&news_guides), ["Guide zebra news"]);
    let (_, none) = call(
        "GET",
        base,
        &a,
        "/api/v1/search?q=zebra&term=category:nothing",
        None,
    );
    assert!(
        titles(&none).is_empty(),
        "an unknown term matches nothing and is not an error"
    );
    // A limit of one still returns the best guide when posts rank higher.
    let (_, one) = call(
        "GET",
        base,
        &a,
        "/api/v1/search?q=zebra&type=guide&limit=1",
        None,
    );
    assert_eq!(one["hits"].as_array().unwrap().len(), 1);

    let q = json!({"query": "{ search(query: \"zebra\", postType: \"guide\", term: \"category:news\") { post { title } snippet } }"});
    let (_, g) = call("POST", base, &a, "/api/graphql", Some(q));
    assert_eq!(g["data"]["search"].as_array().unwrap().len(), 1, "{g}");

    let (s, page) = get_public(base, "/search?s=zebra&type=guide&term=category:news");
    assert_eq!(s, 200);
    assert!(page.contains("Guide zebra news"), "{page}");
    assert!(
        !page.contains("Guide zebra reference") && !page.contains("A post about zebra"),
        "{page}"
    );
}

#[tokio::test]
async fn a_term_change_reaches_the_index() {
    let (_db, server, a) = site().await;
    let base = server.base();
    let (_, news) = call(
        "POST",
        base,
        &a,
        "/api/v1/terms",
        Some(json!({"taxonomy": "category", "name": "News"})),
    );
    let (_, reference) = call(
        "POST",
        base,
        &a,
        "/api/v1/terms",
        Some(json!({"taxonomy": "category", "name": "Reference"})),
    );
    let (status, created) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(json!({
        "type": "guide", "title": "Walrus guide", "status": "published",
        "content": doc("walrus"), "term_ids": [sid(&news["id"])]})),
    );
    assert_eq!(status, 201, "{created}");
    let id = sid(&created["id"]);
    let hits = |term: &str| -> usize {
        let (_, v) = call(
            "GET",
            base,
            &a,
            &format!("/api/v1/search?q=walrus&term={term}"),
            None,
        );
        v["hits"].as_array().unwrap().len()
    };
    let both = || (hits("category:news"), hits("category:reference"));
    assert_eq!(eventually(|h: &(usize, usize)| *h == (1, 0), both), (1, 0));
    let (status, _) = call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{id}"),
        Some(json!({"term_ids": [sid(&reference["id"])]})),
    );
    assert_eq!(status, 200);
    assert_eq!(eventually(|h: &(usize, usize)| *h == (0, 1), both), (0, 1));
}

#[tokio::test]
async fn a_managed_entry_is_read_only_until_detached() {
    let (db, server, a) = site().await;
    let base = server.base();
    let id = post(base, &a, "guide", "Synced", None);
    let plugin: i64 = sqlx::query_scalar(
        "INSERT INTO plugins (id, name, version, capabilities, wasm_sha256) VALUES ($1, 'syncer', '0.1.0', '[]', 'aa') RETURNING id",
    )
    .bind(vyasa_common::next_id_i64())
    .fetch_one(db.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO managed_entries (post_id, plugin_id, ext_key, source_hash, edit_url) VALUES ($1, $2, 'docs/synced.md', 'h', 'https://github.com/o/r/edit/main/docs/synced.md')")
        .bind(id.parse::<i64>().unwrap()).bind(plugin).execute(db.pool()).await.unwrap();
    let (_, one) = call("GET", base, &a, &format!("/api/v1/posts/{id}"), None);
    assert_eq!(one["managed"]["plugin"], "syncer");
    assert_eq!(
        one["managed"]["edit_url"],
        "https://github.com/o/r/edit/main/docs/synced.md"
    );
    let (status, body) = call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{id}"),
        Some(json!({"title": "Edited"})),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body["message"].as_str().unwrap().contains("syncer"));
    // Moving it in the tree is editing it too.
    let (status, _) = call(
        "PUT",
        base,
        &a,
        "/api/v1/post-types/guide/tree",
        Some(json!({"moves": [{"id": id, "parent_id": null, "position": 5}]})),
    );
    assert_eq!(status, 409);
    // Trashing stays possible (the source brings it back when it changes).
    let (status, _) = call("DELETE", base, &a, &format!("/api/v1/posts/{id}"), None);
    assert_eq!(status, 200);
    call(
        "POST",
        base,
        &a,
        &format!("/api/v1/posts/{id}/restore"),
        None,
    );
    let (status, detached) = call(
        "POST",
        base,
        &a,
        &format!("/api/v1/posts/{id}/detach"),
        None,
    );
    assert_eq!(status, 200, "{detached}");
    assert_eq!(detached["managed"]["detached"], true);
    let (status, body) = call(
        "PUT",
        base,
        &a,
        &format!("/api/v1/posts/{id}"),
        Some(json!({"title": "Mine now"})),
    );
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn the_redirect_list_pages_and_says_the_total() {
    let (db, server, a) = site().await;
    let base = server.base();
    for (i, from) in ["/old/a", "/old/b", "/old/c"].iter().enumerate() {
        sqlx::query(
            "INSERT INTO redirects (from_path, to_path, created_at)
             VALUES ($1, '/new', now() - make_interval(mins => $2))",
        )
        .bind(from)
        .bind(i32::try_from(i).unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    }
    let page = |q: &str| {
        let resp = http(
            ureq::get(&format!("{base}/api/v1/redirects{q}"))
                .set("cookie", &a)
                .call(),
        );
        let total = resp.header("x-total-count").map(str::to_owned);
        let rows: Vec<String> = json_of(resp)
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["from_path"].as_str().unwrap().to_owned())
            .collect();
        (total, rows)
    };
    assert_eq!(
        page(""),
        (
            Some("3".into()),
            vec!["/old/a".into(), "/old/b".into(), "/old/c".into()]
        )
    );
    assert_eq!(
        page("?limit=2"),
        (Some("3".into()), vec!["/old/a".into(), "/old/b".into()])
    );
    assert_eq!(
        page("?limit=2&offset=2"),
        (Some("3".into()), vec!["/old/c".into()])
    );
}

/// An entry that asks search engines to skip it (`seo_noindex`, set by the
/// docs plugin on a hidden page, an unreleased version or the product root
/// of its sections) is left out of both llms files, as it is left out of the
/// site's own search; so is one whose canonical is another page (an older
/// docs version), by the sitemap's rule. A self canonical stays listed.
#[tokio::test]
async fn a_noindex_entry_is_not_listed_in_the_llms_files() {
    let (db, server, a) = site().await;
    let base = server.base();
    post(base, &a, "guide", "Shown guide", None);
    let skipped = post(base, &a, "guide", "Skipped guide", None);
    sqlx::query("UPDATE posts SET meta = COALESCE(meta, '{}'::jsonb) || '{\"seo_noindex\":true}'::jsonb WHERE id = $1")
        .bind(skipped.parse::<i64>().unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    let older = post(base, &a, "guide", "Older guide", None);
    sqlx::query("UPDATE posts SET meta = COALESCE(meta, '{}'::jsonb) || '{\"seo_canonical_path\":\"/guide/shown-guide\"}'::jsonb WHERE id = $1")
        .bind(older.parse::<i64>().unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    let selfc = post(base, &a, "guide", "Self guide", None);
    sqlx::query("UPDATE posts SET meta = COALESCE(meta, '{}'::jsonb) || '{\"seo_canonical_path\":\"/guide/self-guide\"}'::jsonb WHERE id = $1")
        .bind(selfc.parse::<i64>().unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    for path in ["/llms.txt", "/llms-full.txt"] {
        let (status, body) = get_public(base, path);
        assert_eq!(status, 200, "{path}");
        assert!(
            body.contains("shown-guide") || body.contains("Shown guide"),
            "{path}: {body}"
        );
        assert!(
            !body.contains("skipped-guide") && !body.contains("Skipped guide"),
            "{path}: {body}"
        );
        assert!(
            !body.contains("Older guide"),
            "{path}: canonical elsewhere: {body}"
        );
        assert!(
            body.contains("Self guide"),
            "{path}: a self canonical stays: {body}"
        );
    }
}

#[tokio::test]
async fn llms_txt_uses_the_entry_text_and_falls_back_to_the_excerpt() {
    let (db, server, a) = site().await;
    let base = server.base();
    let own = post(base, &a, "guide", "Own text", None);
    let blank = post(base, &a, "guide", "Blank text", None);
    // The text breaks the line and writes a link and a tag of its own.
    for (id, text) in [
        (
            &own,
            "Feeding times.\n- [Fake](https://evil.example/x.md) <b>x</b>",
        ),
        (&blank, " \n "),
    ] {
        sqlx::query("UPDATE posts SET excerpt = 'The excerpt.', meta = COALESCE(meta, '{}'::jsonb) || jsonb_build_object('llms_text', $2::text) WHERE id = $1")
            .bind(id.parse::<i64>().unwrap())
            .bind(text)
            .execute(db.pool())
            .await
            .unwrap();
    }
    let (status, llms) = get_public(base, "/llms.txt");
    assert_eq!(status, 200);
    let line = |slug: &str| {
        llms.lines()
            .find(|l| l.contains(slug))
            .unwrap_or_else(|| panic!("{slug}: {llms}"))
            .to_owned()
    };
    assert!(
        line("/own-text.md")
            .ends_with(".md): Feeding times. - \\[Fake\\](https://evil.example/x.md) \\<b>x\\</b>"),
        "{llms}"
    );
    assert!(
        line("/blank-text.md").ends_with(".md): The excerpt."),
        "{llms}"
    );
    assert!(!llms.lines().any(|l| l.starts_with("- [Fake]")), "{llms}");
    // The text is for this file only: the page still uses the excerpt.
    let (_, page) = get_public(base, "/guide/own-text");
    assert!(page.contains("The excerpt."), "{page}");
    assert!(!page.contains("Feeding times."), "{page}");
}

#[tokio::test]
async fn concurrent_parent_rename_and_child_create_keep_consistent_paths() {
    let (_db, server, a) = site().await;
    let base = server.base().to_owned();
    let parent_id = post(&base, &a, "guide", "Guides", None);

    let b1 = base.clone();
    let c1 = a.clone();
    let pid1 = parent_id.clone();
    let rename = tokio::task::spawn_blocking(move || {
        call(
            "PUT",
            &b1,
            &c1,
            &format!("/api/v1/posts/{pid1}"),
            Some(json!({"slug": "docs"})),
        )
    });

    let b2 = base.clone();
    let c2 = a.clone();
    let pid2: i64 = parent_id.parse().unwrap();
    let create_child = tokio::task::spawn_blocking(move || {
        call(
            "POST",
            &b2,
            &c2,
            "/api/v1/posts",
            Some(json!({
                "type": "guide",
                "status": "published",
                "title": "Install",
                "slug": "install",
                "content": doc("Install body"),
                "parent_id": pid2
            })),
        )
    });

    let (r_res, c_res) = tokio::join!(rename, create_child);
    let (rs, rb) = r_res.unwrap();
    let (cs, cb) = c_res.unwrap();
    assert_eq!(rs, 200, "parent rename failed: {rb}");
    assert_eq!(cs, 201, "child create failed: {cb}");

    let child_id = sid(&cb["id"]);
    let (ps, parent_now) = call(
        "GET",
        &base,
        &a,
        &format!("/api/v1/posts/{parent_id}"),
        None,
    );
    let (gs, child_now) = call("GET", &base, &a, &format!("/api/v1/posts/{child_id}"), None);
    assert_eq!(ps, 200, "{parent_now}");
    assert_eq!(gs, 200, "{child_now}");
    assert_eq!(parent_now["path"], "docs", "{parent_now}");
    assert_eq!(
        child_now["path"], "docs/install",
        "child path must reflect parent rename regardless of interleaving: {child_now}"
    );
}

#[tokio::test]
async fn llms_files_list_pages_and_posts_first_and_page_past_500_docs() {
    let (db, server, a) = site().await;
    let base = server.base();
    let author_id: i64 = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap();

    for i in 1..=3 {
        let (status, v) = call(
            "POST",
            base,
            &a,
            "/api/v1/posts",
            Some(json!({
                "type": "page",
                "title": format!("Site Page {i}"),
                "status": "published",
                "content": doc(&format!("page body {i}"))
            })),
        );
        assert_eq!(status, 201, "create page {i}: {v}");
    }
    for i in 1..=2 {
        let (status, v) = call(
            "POST",
            base,
            &a,
            "/api/v1/posts",
            Some(json!({
                "type": "post",
                "title": format!("News Post {i}"),
                "status": "published",
                "content": doc(&format!("post body {i}"))
            })),
        );
        assert_eq!(status, 201, "create post {i}: {v}");
    }

    // Insert 600 published `guide` entries (above the old 500-row cap) cleanly.
    let ids: Vec<i64> = (0..600).map(|_| vyasa_common::next_id_i64()).collect();
    let titles: Vec<String> = (1..=600).map(|i| format!("Doc Entry {i:03}")).collect();
    let slugs: Vec<String> = (1..=600).map(|i| format!("doc-entry-{i:03}")).collect();
    let contents: Vec<serde_json::Value> = (1..=600)
        .map(|i| doc(&format!("doc body {i:03}")))
        .collect();
    sqlx::query(
        "INSERT INTO posts (id, type, status, title, slug, content, author_id, published_at)
         SELECT id, 'guide', 'published', title, slug, content, $5, now()
         FROM UNNEST($1::bigint[], $2::text[], $3::text[], $4::jsonb[]) AS t(id, title, slug, content)",
    )
    .bind(&ids)
    .bind(&titles)
    .bind(&slugs)
    .bind(&contents)
    .bind(author_id)
    .execute(db.pool())
    .await
    .unwrap();

    let (status, llms) = get_public(base, "/llms.txt");
    assert_eq!(status, 200);
    let pages_pos = llms
        .find("## Pages")
        .expect("## Pages missing from /llms.txt");
    let posts_pos = llms
        .find("## Posts")
        .expect("## Posts missing from /llms.txt");
    let guides_pos = llms
        .find("## Guides")
        .expect("## Guides missing from /llms.txt");
    assert!(pages_pos < posts_pos && posts_pos < guides_pos, "{llms}");
    for i in 1..=3 {
        assert!(
            llms.contains(&format!("Site Page {i}")),
            "missing Site Page {i}"
        );
    }
    for i in 1..=2 {
        assert!(
            llms.contains(&format!("News Post {i}")),
            "missing News Post {i}"
        );
    }
    let mut seen_links = std::collections::HashSet::new();
    for line in llms.lines().filter(|l| l.starts_with("- [")) {
        let start = line.find("](").expect("link start") + 2;
        let end = line[start..].find(')').expect("link end") + start;
        let link = &line[start..end];
        assert!(
            seen_links.insert(link.to_owned()),
            "duplicate entry in /llms.txt: {link}"
        );
    }
    for i in 1..=600 {
        assert!(
            llms.contains(&format!("/guide/doc-entry-{i:03}.md")),
            "missing doc-entry-{i:03} from /llms.txt"
        );
    }

    let (full_status, full) = get_public(base, "/llms-full.txt");
    assert_eq!(full_status, 200);
    assert!(full.contains("Site Page 1") && full.contains("News Post 1"));
    assert!(full.contains("Doc Entry 001") && full.contains("Doc Entry 600"));
}

#[tokio::test]
async fn llms_files_truncate_honestly_at_scan_cap_and_skip_password_rows_in_sql() {
    let (db, server, a) = site().await;
    let base = server.base();
    let author_id: i64 = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap();

    let (status, v) = call(
        "POST",
        base,
        &a,
        "/api/v1/posts",
        Some(json!({
            "type": "page",
            "title": "Visible Home Page",
            "status": "published",
            "content": doc("visible page")
        })),
    );
    assert_eq!(status, 201, "{v}");

    // Insert 10,100 noindex guide rows (more than LLMS_MAX_SCANNED) and 100
    // password-protected rows; SQL filters password-protected rows before counting.
    sqlx::query(
        "INSERT INTO posts (id, type, status, title, slug, content, meta, author_id, published_at)
         SELECT $1 + g, 'guide', 'published', 'Hidden Guide ' || g, 'hidden-guide-' || g,
                '{}'::jsonb, '{\"seo_noindex\": true}'::jsonb, $2, now()
         FROM generate_series(1, 10100) AS g",
    )
    .bind(vyasa_common::next_id_i64())
    .bind(author_id)
    .execute(db.pool())
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO posts (id, type, status, title, slug, content, password_hash, author_id, published_at)
         SELECT $1 + g, 'guide', 'published', 'Locked Guide ' || g, 'locked-guide-' || g,
                '{}'::jsonb, 'locked', $2, now()
         FROM generate_series(1, 100) AS g",
    )
    .bind(vyasa_common::next_id_i64())
    .bind(author_id)
    .execute(db.pool())
    .await
    .unwrap();

    for endpoint in ["/llms.txt", "/llms-full.txt"] {
        let (status, body) = get_public(base, endpoint);
        assert_eq!(status, 200, "{endpoint}");
        assert!(body.contains("Visible Home Page"), "{endpoint}: {body}");
        assert!(!body.contains("Hidden Guide"), "{endpoint}");
        assert!(!body.contains("Locked Guide"), "{endpoint}");
        assert!(
            body.contains("Truncated after 1 entries (max 5000 listed, 10000 scanned)."),
            "{endpoint}: {body}"
        );
        assert!(
            !body.contains("full list"),
            "{endpoint} must not promise full sitemap: {body}"
        );
        assert!(
            body.contains("/sitemap.xml"),
            "{endpoint} must point a cut reader at the sitemap: {body}"
        );
    }
}

#[tokio::test]
async fn llms_files_sql_password_filter_skips_locked_rows_before_scan_cap() {
    let (db, server, _a) = site().await;
    let base = server.base();
    let author_id: i64 = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap();

    // Insert 4,000 visible guides with an older `published_at` and 6,100
    // password-locked guides with a newer `published_at` (10,100 total > 10,000
    // scan cap). Because SQL excludes password-protected rows before applying
    // LIMIT/OFFSET, all 4,000 visible guides (including the oldest one) are
    // returned with no truncation.
    sqlx::query(
        "INSERT INTO posts (id, type, status, title, slug, content, meta, author_id, published_at)
         SELECT $1 + g, 'guide', 'published', 'Visible Guide ' || g, 'visible-guide-' || g,
                '{}'::jsonb, '{}'::jsonb, $2, now() - interval '1 day' - (g * interval '1 second')
         FROM generate_series(1, 4000) AS g",
    )
    .bind(vyasa_common::next_id_i64())
    .bind(author_id)
    .execute(db.pool())
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO posts (id, type, status, title, slug, content, password_hash, author_id, published_at)
         SELECT $1 + g, 'guide', 'published', 'Locked Guide ' || g, 'locked-guide-' || g,
                '{}'::jsonb, 'locked', $2, now() - (g * interval '1 millisecond')
         FROM generate_series(1, 6100) AS g",
    )
    .bind(vyasa_common::next_id_i64())
    .bind(author_id)
    .execute(db.pool())
    .await
    .unwrap();

    for endpoint in ["/llms.txt", "/llms-full.txt"] {
        let (status, body) = get_public(base, endpoint);
        assert_eq!(status, 200, "{endpoint}");
        assert!(
            body.contains("Visible Guide 4000"),
            "{endpoint} must list the oldest visible guide: tail={}",
            &body[body.len().saturating_sub(400)..]
        );
        assert!(!body.contains("Locked Guide"), "{endpoint}");
        assert!(
            !body.contains("Truncated after"),
            "{endpoint} must not truncate when only 4000 visible rows exist"
        );
    }
}
