#![allow(clippy::unwrap_used)]

use serde_json::json;

use super::*;

fn page(id: i64, address: &str, blocks: &Value) -> Page {
    let doc = json!({"schema_version": 1, "blocks": blocks});
    Page {
        id,
        addresses: vec![address.to_owned()],
        document: BlockDocument::from_json(doc).unwrap(),
    }
}

fn says(html: &str) -> Value {
    json!([{"kind": "paragraph", "attrs": {"text": html}}])
}

fn to(address: &str) -> String {
    format!("<a href=\"{address}\">the other page</a>")
}

fn site(pages: Vec<Page>) -> Site {
    Site {
        now: Utc::now(),
        hosts: vec!["example.org".to_owned()],
        menu: pages.iter().map(|p| p.addresses[0].clone()).collect(),
        pages,
        also_open: Vec::new(),
        redirects: Vec::new(),
        shapes: Shapes {
            posts: PermalinkPattern("/post/{slug}".to_owned()),
            types: vec!["recipes".to_owned()],
        },
        colours: Vec::new(),
    }
}

fn kinds(site: &Site) -> Vec<&'static str> {
    audit(site).iter().map(|f| f.detail.kind()).collect()
}

/// The findings of one page that says `html`.
fn linking(html: &str) -> Vec<&'static str> {
    kinds(&site(vec![page(1, "/a", &says(html))]))
}

#[test]
fn a_clean_site_has_no_findings() {
    let a = page(
        1,
        "/post/a",
        &json!([
            {"kind": "heading", "attrs": {"level": 2, "text": "Bread"}},
            {"kind": "paragraph", "attrs": {"text": to("/about")}},
            {"kind": "image", "attrs": {"url": "/i.png", "alt": "A loaf"}},
            {"kind": "table", "attrs": {"header": ["Flour"], "rows": [["500 g"]]}}
        ]),
    );
    let b = page(2, "/about", &says("We bake every morning before seven."));
    assert_eq!(audit(&site(vec![a, b])), []);
}

#[test]
fn a_link_to_no_page_is_broken_once_per_block() {
    let html = format!(
        "{} and {}",
        to("/post/draft"),
        to("https://Example.org/gone/")
    );
    let found = audit(&site(vec![page(1, "/a", &says(&html))]));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].block, [0]);
    assert_eq!(
        found[0].detail,
        Detail::BrokenLink {
            addresses: vec![
                "/post/draft".to_owned(),
                "https://Example.org/gone/".to_owned()
            ]
        }
    );
    assert_eq!(linking(&to("/recipes/soup/cold")), ["broken_link"]);
}

#[test]
fn a_redirected_address_is_not_broken() {
    let mut site = site(vec![
        page(1, "/a", &says(&to("/post/old/?x=1#y"))),
        page(2, "/post/new", &says("Moved here.")),
    ]);
    site.menu = vec!["/a".to_owned()];
    assert_eq!(kinds(&site), ["broken_link", "orphan"]);
    site.redirects = vec![("/post/old".to_owned(), "/post/new".to_owned())];
    assert_eq!(audit(&site), []);
}

#[test]
fn an_address_the_audit_cannot_decide_is_not_reported() {
    for address in [
        "/",
        "/search",
        "/category/news",
        "/tag/a/feed.xml",
        "/author/asha",
        "/archive/2026/3",
        "/feed.xml",
        "/api/v1/media/4/raw",
        "/api/v1/plugin/shop/cart",
        "/docs/guide/start",
        "/docs",
        "/post/a.md",
        "/two/segments",
        "relative",
        "#top",
        "mailto:a@example.org",
        "https://elsewhere.test/gone",
        "//elsewhere.test/gone",
        "/recipes",
    ] {
        assert_eq!(linking(&to(address)), Vec::<&str>::new(), "{address}");
    }
}

#[test]
fn an_address_that_opens_an_unaudited_page_is_not_broken() {
    let mut site = site(vec![page(1, "/a", &says(&to("/caf%C3%A9")))]);
    site.also_open = vec!["/café".to_owned()];
    assert_eq!(audit(&site), []);
}

#[test]
fn a_page_only_a_menu_links_to_is_no_orphan() {
    let mut site = site(vec![page(1, "/a", &says("Alone."))]);
    assert_eq!(audit(&site), []);
    site.menu.clear();
    assert_eq!(kinds(&site), ["orphan"]);
}

#[test]
fn a_link_to_itself_leaves_a_page_an_orphan() {
    let mut site = site(vec![page(1, "/a", &says(&to("/a")))]);
    site.menu.clear();
    assert_eq!(kinds(&site), ["orphan"]);
}

#[test]
fn pictures_headings_and_tables_are_checked_where_they_stand() {
    let blocks = json!([
        {"kind": "group", "attrs": {}, "children": [
            {"kind": "heading", "attrs": {"level": 2, "text": "Two"}},
            {"kind": "heading", "attrs": {"level": 4, "text": "Four"}}
        ]},
        {"kind": "gallery", "attrs": {}, "children": [
            {"kind": "image", "attrs": {"url": "/i.png", "alt": " "}}
        ]},
        {"kind": "table", "attrs": {"header": [""], "rows": [["1"]]}}
    ]);
    let found = audit(&site(vec![page(1, "/a", &blocks)]));
    let at: Vec<(&str, &[usize])> = found
        .iter()
        .map(|f| (f.detail.kind(), f.block.as_slice()))
        .collect();
    assert_eq!(
        at,
        [
            ("skipped_heading", &[0, 1][..]),
            ("missing_alt", &[1, 0][..]),
            ("table_without_header", &[2][..]),
        ]
    );
}

#[test]
fn what_html_covers_and_listed_galleries_show_is_checked() {
    let blocks = json!([
        {"kind": "cover", "attrs": {"url": "/c.png", "text": "Cover"}},
        {"kind": "heading", "attrs": {"level": 3, "text": "Three"}},
        {"kind": "html", "attrs": {"html":
            "<h5>Five</h5><img src=\"/i.png\"><table><tr><td>1</td></tr></table>"}},
        {"kind": "html", "attrs": {"html":
            "<h6>Six</h6><img src=\"/i.png\" alt=\"A\"><table><tr><th>N</th></tr></table>"}},
        {"kind": "gallery", "attrs": {"items": [{"url": "https://e.test/i.png"}]}},
        {"kind": "gallery", "attrs": {"items": [{"url": "https://e.test/i.png"}]},
         "children": [{"kind": "image", "attrs": {"url": "/i.png", "alt": "A"}}]}
    ]);
    let found = audit(&site(vec![page(1, "/a", &blocks)]));
    let at: Vec<(&str, &[usize])> = found
        .iter()
        .filter(|f| f.detail.kind() != "orphan")
        .map(|f| (f.detail.kind(), f.block.as_slice()))
        .collect();
    assert_eq!(
        at,
        [
            ("skipped_heading", &[2][..]),
            ("missing_alt", &[2][..]),
            ("table_without_header", &[2][..]),
            ("missing_alt", &[4][..]),
        ]
    );
}

#[test]
fn a_link_that_says_nothing_is_vague() {
    assert_eq!(
        linking("<a href=\"https://elsewhere.test\">Click  Here</a>"),
        ["vague_link"]
    );
    assert_eq!(
        linking("<a href=\"https://elsewhere.test\">here is the plan</a>"),
        Vec::<&str>::new()
    );
}

#[test]
fn near_copies_are_measured_by_the_shorter_page() {
    let long = "one two three four five six seven eight nine ten eleven twelve";
    let copy = format!("{long} and then a long tail of other words that only this one has");
    let found = audit(&site(vec![
        page(1, "/a", &says(long)),
        page(2, "/b", &says(&copy)),
        page(
            3,
            "/c",
            &says("nothing at all in common with the others here"),
        ),
    ]));
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].page, found[0].other), (Some(1), Some(2)));
    assert_eq!(found[0].detail, Detail::Duplicate { percent: 100 });
}

#[test]
fn a_sentence_shared_with_a_short_page_is_no_copy() {
    let line = "ask us for the price list today";
    let long = format!("{line} and then a long tail of other words that only this one has");
    let pages = vec![page(1, "/a", &says(line)), page(2, "/b", &says(&long))];
    assert_eq!(audit(&site(pages)), Vec::new());
}

#[test]
fn words_on_many_pages_are_no_copy() {
    let line = "every page of this site ends with the same long note about delivery and returns";
    let pages = |count: i64| {
        (1..=count)
            .map(|id| page(id, &format!("/p{id}"), &says(line)))
            .collect::<Vec<_>>()
    };
    assert_eq!(audit(&site(pages(20))).len(), 190);
    assert_eq!(audit(&site(pages(21))), Vec::new());
}

#[test]
fn a_faint_colour_pair_is_found() {
    let mut site = site(Vec::new());
    let pair = |colour: &str| ColourPair {
        foreground: "text".to_owned(),
        background: "bg".to_owned(),
        dark: false,
        colour: HexColor(colour.to_owned()),
        behind: HexColor("#ffffff".to_owned()),
    };
    site.colours = vec![pair("#000000"), pair("#cccccc")];
    assert_eq!(kinds(&site), ["contrast"]);
}
