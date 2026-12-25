use serde_json::{json, Value};
use vyasa_core::block::{Block, BlockDocument};

use super::*;

fn blocks(value: Value) -> Vec<Block> {
    let mut document = json!({"schema_version": 1});
    document["blocks"] = value;
    BlockDocument::from_json(document)
        .expect("test blocks")
        .blocks
}

fn para(text: &str) -> Value {
    json!({"kind": "paragraph", "attrs": {"text": text}})
}

fn request(post: Value, start: usize, len: usize) -> WritingRequest {
    WritingRequest {
        site_name: "Kitchen Notes".into(),
        site_description: String::new(),
        style_guide: None,
        post_title: "Bread".into(),
        blocks: blocks(post),
        kind: if len == 0 {
            WritingKind::Continue
        } else {
            WritingKind::Rewrite
        },
        span: Span { start, len },
        request: "Make it plainer.".into(),
    }
}

async fn replace(toolbox: &mut WritingToolbox<'_>, new: Value) -> Result<String, String> {
    toolbox
        .call(
            "replace_span",
            &json!({"blocks": new, "summary": "Plainer."}),
        )
        .await
}

#[tokio::test]
async fn a_writing_run_changes_only_the_span() {
    let request = request(json!([para("one"), para("two"), para("three")]), 1, 1);
    let mut toolbox = WritingToolbox::new(&request);
    replace(&mut toolbox, json!([para("2a"), para("2b")]))
        .await
        .expect("accepted");
    let WritingOutcome::Changed { blocks: now, .. } = toolbox.outcome else {
        panic!("no change recorded");
    };
    assert_eq!(
        now,
        blocks(json!([para("one"), para("2a"), para("2b"), para("three")]))
    );
}

#[tokio::test]
async fn a_lost_link_is_refused_and_named() {
    let cases = [
        (
            para("See <a href=\"/a?x=1&amp;y=2\">this</a>."),
            "/a?x=1&y=2",
        ),
        (para("See <a href='/gone'>this</a>."), "/gone"),
        (
            json!({"kind": "image", "attrs": {"mediaId": 7}}),
            "/api/v1/media/7/raw",
        ),
        (
            json!({"kind": "code", "attrs": {"code": "cargo run"}}),
            "cargo run",
        ),
        (
            json!({"kind": "button", "attrs": {"label": "Go", "href": "/go"}}),
            "/go",
        ),
        (
            json!({"kind": "form", "attrs": {"form_slug": "contact"}}),
            "contact",
        ),
        (
            json!({"kind": "list", "children": [para("<a href=\"/item\">x</a>")]}),
            "/item",
        ),
    ];
    for (block, named) in cases {
        let request = request(json!([block]), 0, 1);
        let mut toolbox = WritingToolbox::new(&request);
        let refused = replace(&mut toolbox, json!([para("shorter")]))
            .await
            .expect_err(named);
        assert!(refused.contains(named), "{named}: {refused}");
        assert_eq!(toolbox.outcome, WritingOutcome::Nothing);
    }
}

#[tokio::test]
async fn an_emptied_link_counts_as_lost() {
    let request = request(json!([para("<a href=\"/a\">here</a>")]), 0, 1);
    let mut toolbox = WritingToolbox::new(&request);
    let refused = replace(&mut toolbox, json!([para("here<a href=\"/a\"> </a>")])).await;
    assert!(refused.is_err());
}

#[tokio::test]
async fn a_new_address_is_refused() {
    let mut request = request(
        json!([para("plain"), para("<a href=\"/about\">us</a>")]),
        0,
        1,
    );
    request.request = "Link to /menu, please.".into();
    let mut toolbox = WritingToolbox::new(&request);
    for bad in ["https://elsewhere.example/", "/men", "/menu/x"] {
        let text = format!("<a href=\"{bad}\">x</a>");
        let refused = replace(&mut toolbox, json!([para(&text)])).await;
        assert!(refused.expect_err(bad).contains(bad));
    }
    for good in ["/menu", "/about"] {
        let text = format!("<a href=\"{good}\">x</a>");
        replace(&mut toolbox, json!([para(&text)]))
            .await
            .expect(good);
    }
    assert_eq!((toolbox.total_ops, toolbox.valid_ops), (5, 2));
}

#[tokio::test]
async fn a_block_without_an_address_is_not_added() {
    let code = |text: &str| json!({"kind": "code", "attrs": {"code": text}});
    let request = request(json!([para("one"), code("ls")]), 0, 2);
    let mut toolbox = WritingToolbox::new(&request);
    for bad in [
        json!([para("one"), code("ls"), code("ls")]),
        json!([para("one"), code("ls"), code("rm -r build")]),
    ] {
        let refused = replace(&mut toolbox, bad.clone()).await;
        assert!(
            refused
                .expect_err("added")
                .contains("only a person can add"),
            "{bad}"
        );
    }
    replace(&mut toolbox, json!([para("1"), code("ls")]))
        .await
        .expect("the block that was there stays");
}

#[tokio::test]
async fn what_is_kept_must_stay_where_a_reader_sees_it() {
    let link = "<a href=\"/a\">x</a>";
    for (old, moved) in [
        (
            json!({"kind": "image", "attrs": {"mediaId": 7}}),
            json!({"kind": "paragraph", "attrs": {"text": "t", "mediaId": 7}}),
        ),
        (
            para(link),
            json!({"kind": "paragraph", "attrs": {"text": "t", "caption": link}}),
        ),
        (
            json!({"kind": "button", "attrs": {"label": "Go", "href": "/go"}}),
            json!({"kind": "paragraph", "attrs": {"text": "Go", "href": "/go"}}),
        ),
    ] {
        let request = request(json!([old]), 0, 1);
        let mut toolbox = WritingToolbox::new(&request);
        let refused = replace(&mut toolbox, json!([moved.clone()])).await;
        assert!(refused.expect_err("moved").contains("loses"), "{moved}");
    }
}

#[tokio::test]
async fn a_timed_item_of_a_list_is_read_like_any_other() {
    let list = |text: &str| {
        json!({"kind": "list", "children": [{
            "kind": "timed",
            "attrs": {"from": "2026-01-01T00:00:00Z"},
            "children": [para(text)],
        }]})
    };
    let request = request(json!([list("<a href=\"/a\">x</a>")]), 0, 1);
    let mut toolbox = WritingToolbox::new(&request);
    let gone = replace(&mut toolbox, json!([list("x")])).await;
    assert!(gone.expect_err("lost").contains("loses"));
    let both = "<a href=\"/a\">x</a> <a href=\"/new\">y</a>";
    let added = replace(&mut toolbox, json!([list(both)])).await;
    assert!(added.expect_err("added").contains("adds"));
}

#[tokio::test]
async fn an_address_written_as_text_is_refused_too() {
    let request = request(json!([para("Read https://known.example/a.")]), 0, 1);
    let mut toolbox = WritingToolbox::new(&request);
    for bad in [
        "Go to https://elsewhere.example/x today.",
        "Mail mailto:a@elsewhere.example now.",
        "See (www.elsewhere.example).",
        "See //elsewhere.example/x.",
        "Go to https&#58;//elsewhere.example/x today.",
        "Go to https&#x3A;&sol;&sol;elsewhere.example/x today.",
        "Reference:https://elsewhere.example/x",
        "Write to me:mailto:a@elsewhere.example",
    ] {
        let refused = replace(&mut toolbox, json!([para(bad)])).await;
        assert!(
            refused.expect_err(bad).contains("adds the address"),
            "{bad}"
        );
    }
    replace(
        &mut toolbox,
        json!([para("It is at “https://known.example/a”.")]),
    )
    .await
    .expect("the post's own address");
    replace(
        &mut toolbox,
        json!([para("Reference:https://known.example/a")]),
    )
    .await
    .expect("the post's own address with a word stuck to it");
}

#[test]
fn a_selection_too_long_for_the_prompt_is_refused() {
    let long = "word ".repeat(9_000);
    let post = json!([para(&long), para("two")]);
    assert!(request(post.clone(), 0, 1).validate().is_err());
    assert!(request(post, 1, 1).validate().is_ok());
}

#[tokio::test]
async fn an_invalid_or_unchanged_edit_is_refused() {
    let request = request(json!([para("one")]), 0, 1);
    let mut toolbox = WritingToolbox::new(&request);
    for bad in [
        json!([]),
        json!([para("one")]),
        json!([{"kind": "nonsense"}]),
        json!([{"kind": "heading", "attrs": {"text": "x", "level": 1}}]),
    ] {
        assert!(replace(&mut toolbox, bad.clone()).await.is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_long_post_is_read_in_pages() {
    let long = "word ".repeat(600);
    let request = request(json!([para(&long), para(&long), para(&long)]), 0, 1);
    let mut toolbox = WritingToolbox::new(&request);
    let page = toolbox.call("read_post", &json!({})).await.expect("read");
    assert!(page.ends_with("More from index 1."), "{}", page.len());
}

#[test]
fn a_request_no_run_could_answer_is_refused() {
    let post = json!([para("one")]);
    assert!(request(post.clone(), 0, 1).validate().is_ok());
    assert!(request(post.clone(), 1, 0).validate().is_ok());
    assert!(request(post.clone(), 1, 1).validate().is_err());
    let mut wrong = request(post.clone(), 0, 1);
    wrong.kind = WritingKind::Draft;
    assert!(wrong.validate().is_err());
    let mut long = request(post, 0, 1);
    long.request = "x".repeat(MAX_REQUEST_CHARS + 1);
    assert!(long.validate().is_err());
}

#[tokio::test]
async fn a_scripted_run_recovers_from_a_refused_edit() {
    use crate::agent::tests::{NullSink, Scripted};

    let request = request(
        json!([para("See <a href=\"/a\">this</a> now."), para("two")]),
        0,
        1,
    );
    let step = |text: &str| {
        json!({
            "thought": "edit",
            "tool": "replace_span",
            "input": {"blocks": [para(text)], "summary": "Plainer."},
            "reply": "",
        })
        .to_string()
    };
    let lost = step("See this.");
    let kept = step("See <a href=\"/a\">this</a>.");
    let done = json!({"thought": "done", "tool": "done", "input": {}, "reply": "Made it plainer."})
        .to_string();
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let provider = Scripted::new(&[&lost, &kept, &done]);
        let out = run(harness, &provider, None, &NullSink, "scripted", &request)
            .await
            .expect("runs");
        assert_eq!((out.total_ops, out.valid_ops), (2, 1));
        assert_eq!(out.agent.reply, "Made it plainer.");
        let WritingOutcome::Changed { blocks: now, .. } = out.outcome else {
            panic!("no change recorded");
        };
        assert_eq!(
            now,
            blocks(json!([para("See <a href=\"/a\">this</a>."), para("two")]))
        );
    }
}
