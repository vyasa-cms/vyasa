//! However many FAQs a page shows, it describes them in one `FAQPage`.

#![allow(clippy::expect_used)]

use vyasa_themes::{Engine, MapSettings, PageContext, Section, TokenSet};

#[path = "support/fake_queries.rs"]
mod fake_queries;
#[path = "support/marker.rs"]
mod marker;

fn faq(id: &str, items: serde_json::Value) -> Section {
    let mut section = Section::new(id, "faq");
    let mut settings = MapSettings::default();
    settings.set("items".to_owned(), items);
    section.settings = settings;
    section
}

fn render(page: &PageContext) -> String {
    let layout = vyasa_themes::Layout::default();
    let tokens = TokenSet::default();
    let engine = Engine::builtin().expect("engine");
    marker::render(&engine, &layout, &tokens, page)
}

/// Question names of every `FAQPage` on the page, one list per script.
fn faq_pages(html: &str) -> Vec<Vec<String>> {
    html.split("<script type=\"application/ld+json\">")
        .skip(1)
        .map(|s| s.split("</script>").next().expect("closed script"))
        .map(|s| serde_json::from_str::<serde_json::Value>(s).expect("valid JSON"))
        .filter(|doc| doc["@type"] == "FAQPage")
        .map(|doc| {
            doc["mainEntity"]
                .as_array()
                .expect("questions")
                .iter()
                .map(|q| q["name"].as_str().expect("name").to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn a_page_has_one_faq_page() {
    let mut page = marker::page(vec![
        faq(
            "one",
            serde_json::json!([{"title": "First?", "body": "1"}, {"title": "why?", "body": "no"}]),
        ),
        Section::new("body", "post-content"),
        faq(
            "two",
            serde_json::json!([{"title": "Second?", "body": "2"}, {"title": "FIRST?", "body": "x"}]),
        ),
    ]);
    page.faq = vec![("Why?".into(), "So.".into())];
    let html = render(&page);
    assert_eq!(faq_pages(&html), [["Why?", "First?", "Second?"]]);
    let head = html.find("</head>").expect("head");
    assert!(html.find("FAQPage").expect("script") < head);
    // The sections still show every question they were given.
    assert_eq!(html.matches("class=\"vy-faq-item\"").count(), 4);
}

#[test]
fn a_page_without_questions_has_no_faq_page() {
    let page = marker::page(vec![
        faq("empty", serde_json::json!([{"title": "No answer?"}])),
        Section::new("body", "post-content"),
    ]);
    assert!(faq_pages(&render(&page)).is_empty());
}
