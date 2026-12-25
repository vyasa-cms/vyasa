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

fn heading(level: u8, text: &str) -> Value {
    json!({"kind": "heading", "attrs": {"level": level, "text": text}})
}

fn request(post: Value) -> SeoRequest {
    SeoRequest {
        site_name: "Kitchen Notes".into(),
        site_description: String::new(),
        post: SeoPost {
            id: 1,
            title: "Bread".into(),
            excerpt: "A loaf.".into(),
            blocks: blocks(post),
            search_title: "Bread".into(),
            search_description: "A loaf.".into(),
        },
        linkable: vec![Linkable {
            id: 2,
            title: "Sourdough starter".into(),
            excerpt: "Flour and water.".into(),
            address: "/post/2?a=1&b=2".into(),
        }],
        others: vec![
            Other {
                title: "Rye bread at home".into(),
                description: "How to bake a dense rye loaf in an ordinary home oven.".into(),
                readable: true,
            },
            Other {
                title: "Our secret winter menu".into(),
                description: "Not out yet: the dishes we will serve from the first of December."
                    .into(),
                readable: false,
            },
        ],
        request: None,
    }
}

async fn call(toolbox: &mut SeoToolbox<'_>, tool: &str, input: Value) -> Result<String, String> {
    toolbox.call(tool, &input).await
}

async fn link(toolbox: &mut SeoToolbox<'_>, block: usize, words: &str) -> Result<String, String> {
    call(
        toolbox,
        "add_link",
        json!({"block": block, "words": words, "post_id": 2}),
    )
    .await
}

fn changed(toolbox: SeoToolbox<'_>) -> Vec<Block> {
    match toolbox.finish() {
        SeoOutcome::Changed { blocks, .. } => blocks,
        other => panic!("no repair recorded: {other:?}"),
    }
}

#[tokio::test]
async fn a_link_keeps_the_markup_around_it() {
    let request = request(json!([
        para("Feed your <strong>starter</strong> daily &amp; keep the jar clean."),
        {"kind": "list", "attrs": {"ordered": false}, "children": [para("Use a jar.")]},
        {"kind": "table", "attrs": {"rows": [["rye", "<em>whole</em> flour"]]}},
    ]));
    let mut toolbox = SeoToolbox::new(&request);
    for (block, words) in [(0, "starter"), (0, "jar"), (2, "jar"), (3, "whole")] {
        link(&mut toolbox, block, words).await.expect(words);
    }
    let a = "<a href=\"/post/2?a=1&amp;b=2\">";
    let now = changed(toolbox);
    assert_eq!(
        now,
        blocks(json!([
            para(&format!(
                "Feed your <strong>{a}starter</a></strong> daily &amp; keep the {a}jar</a> clean."
            )),
            {"kind": "list", "attrs": {"ordered": false},
             "children": [para(&format!("Use a {a}jar</a>."))]},
            {"kind": "table", "attrs": {"rows": [["rye", format!("<em>{a}whole</a></em> flour")]]}},
        ]))
    );
}

#[tokio::test]
async fn words_that_cannot_take_a_link_are_refused_and_change_nothing() {
    let request = request(json!([
        para("See <a href=\"/x\" title=\"a > b\">my starter</a> and <code>jar</code>."),
        para("A sour<b>dough</b> loaf, loaf after loaf."),
        heading(2, "Loaf"),
    ]));
    let mut toolbox = SeoToolbox::new(&request);
    for (block, words, says) in [
        (0, "starter", "already in a link"),
        (0, "jar", "already in a link"),
        (0, "title", "does not have"),
        (1, "sourdough", "formatting splits"),
        (1, "sour", "does not have"),
        (1, "lo", "does not have"),
        (1, "loaf", "give occurrence 1 to 3"),
        (2, "Loaf", "does not have"),
        (9, "loaf", "there is no block 9"),
    ] {
        let error = link(&mut toolbox, block, words).await.expect_err(words);
        assert!(error.contains(says), "{words}: {error}");
    }
    assert_eq!(toolbox.finish(), SeoOutcome::Nothing);
}

#[tokio::test]
async fn a_link_never_cuts_a_character_reference() {
    let request = request(json!([
        para("Text &copy; here."),
        para("Text &copy 2026."),
        para("AT&T and a copy."),
    ]));
    let mut toolbox = SeoToolbox::new(&request);
    for (block, words) in [(0, "copy"), (1, "copy")] {
        let error = link(&mut toolbox, block, words).await.expect_err(words);
        assert!(error.contains("splits"), "{words}: {error}");
    }
    link(&mut toolbox, 2, "copy").await.expect("plain words");
}

#[tokio::test]
async fn a_link_goes_only_to_a_post_on_the_list() {
    let request = request(json!([para("Feed the starter.")]));
    let mut toolbox = SeoToolbox::new(&request);
    for (id, says) in [(1, "itself"), (7, "not one of the linkable posts")] {
        let input = json!({"block": 0, "words": "starter", "post_id": id});
        let error = call(&mut toolbox, "add_link", input)
            .await
            .expect_err("refused");
        assert!(error.contains(says), "{error}");
    }
    assert_eq!((toolbox.total_ops, toolbox.valid_ops), (2, 0));
    assert_eq!(toolbox.finish(), SeoOutcome::Nothing);
}

#[tokio::test]
async fn a_long_or_double_title_is_refused_and_named() {
    let request = request(json!([para("Feed the starter.")]));
    let mut toolbox = SeoToolbox::new(&request);
    for (input, says) in [
        (json!({"title": "x".repeat(61)}), "61 characters"),
        (
            json!({"title": "rye  bread AT home"}),
            "\"Rye bread at home\"",
        ),
        (json!({"title": "Our secret winter menu"}), "another page"),
        (json!({"description": "Too short."}), "10 characters"),
        (json!({"description": "d".repeat(156)}), "156 characters"),
        (
            json!({"description": "How to bake a dense rye loaf in an ordinary home oven."}),
            "\"Rye bread at home\"",
        ),
    ] {
        let error = call(&mut toolbox, "set_search_fields", input)
            .await
            .expect_err(says);
        assert!(error.contains(says), "{error}");
    }
    assert_eq!(toolbox.finish(), SeoOutcome::Nothing);
}

#[test]
fn a_title_the_asker_may_not_read_is_not_in_the_task() {
    let task = request(json!([para("Feed the starter.")])).task();
    assert!(task.contains("Rye bread at home"));
    assert!(!task.contains("secret winter"), "{task}");
}

#[tokio::test]
async fn alt_text_goes_only_on_an_image_and_is_not_its_file_name() {
    let request = request(json!([
        {"kind": "image", "attrs": {"url": "/media/rye-loaf.jpg?w=2", "alt": ""}},
        para("Feed the starter."),
    ]));
    let mut toolbox = SeoToolbox::new(&request);
    for (block, text, says) in [
        (0, "Rye-Loaf.JPG", "file's name"),
        (0, "rye-loaf", "file's name"),
        (0, "IMG_2041.png", "file's name"),
        (1, "A loaf", "not an image"),
    ] {
        let input = json!({"block": block, "text": text});
        let error = call(&mut toolbox, "set_alt", input).await.expect_err(text);
        assert!(error.contains(says), "{error}");
    }
    let input = json!({"block": 0, "text": "A sliced rye loaf on a board"});
    call(&mut toolbox, "set_alt", input).await.expect("set");
    assert_eq!(
        changed(toolbox)[0].attrs["alt"],
        "A sliced rye loaf on a board"
    );
}

#[tokio::test]
async fn alt_text_the_writer_gave_is_left_alone() {
    let request = request(json!([
        {"kind": "image", "attrs": {"url": "/media/a.jpg", "alt": "Grandmother's loaf"}},
        {"kind": "image", "attrs": {"url": "/media/rye-loaf.jpg", "alt": "rye-loaf.jpg"}},
    ]));
    let mut toolbox = SeoToolbox::new(&request);
    let input = json!({"block": 0, "text": "A loaf of bread"});
    let error = call(&mut toolbox, "set_alt", input)
        .await
        .expect_err("kept");
    assert!(error.contains("already has alt text"), "{error}");
    // A file's name is no description, and the run may correct its own text.
    for text in ["A rye loaf", "A sliced rye loaf"] {
        let input = json!({"block": 1, "text": text});
        call(&mut toolbox, "set_alt", input).await.expect(text);
    }
    let blocks = changed(toolbox);
    assert_eq!(blocks[0].attrs["alt"], "Grandmother's loaf");
    assert_eq!(blocks[1].attrs["alt"], "A sliced rye loaf");
}

#[tokio::test]
async fn heading_levels_left_out_of_order_are_put_back() {
    let request = request(json!([heading(2, "Flour"), heading(4, "Water")]));
    let mut toolbox = SeoToolbox::new(&request);
    let said = call(
        &mut toolbox,
        "set_heading_level",
        json!({"block": 1, "level": 5}),
    )
    .await
    .expect("set");
    assert!(said.contains("out of order"), "{said}");
    assert_eq!(toolbox.finish(), SeoOutcome::Nothing);

    let mut toolbox = SeoToolbox::new(&request);
    call(
        &mut toolbox,
        "set_heading_level",
        json!({"block": 1, "level": 3}),
    )
    .await
    .expect("set");
    assert_eq!(changed(toolbox)[1].attrs["level"], 3);
}

#[tokio::test]
async fn no_change_carries_its_reason() {
    let request = request(json!([para("Feed the starter.")]));
    let mut toolbox = SeoToolbox::new(&request);
    call(&mut toolbox, "no_change", json!({"reason": "All is well."}))
        .await
        .expect("noted");
    assert_eq!(
        toolbox.finish(),
        SeoOutcome::NoChange {
            reason: "All is well.".into()
        }
    );
}

/// A text without its tags.
fn words(html: &str) -> String {
    let mut inside = false;
    html.chars()
        .filter(|&c| {
            let tag = inside || c == '<';
            inside = tag && c != '>';
            !tag
        })
        .collect()
}

#[tokio::test]
async fn an_seo_run_never_changes_a_word() {
    let request = request(json!([
        heading(3, "Flour"),
        {"kind": "image", "attrs": {"url": "/media/loaf.jpg", "alt": ""}},
        para("Feed your <strong>starter</strong> daily &amp; keep it warm."),
    ]));
    let mut toolbox = SeoToolbox::new(&request);
    for (tool, input) in [
        (
            "set_search_fields",
            json!({
                "title": "Bread at home",
                "description": "Feed a starter, keep it warm and bake a plain loaf at home.",
            }),
        ),
        ("set_alt", json!({"block": 1, "text": "A loaf on a board"})),
        ("set_heading_level", json!({"block": 0, "level": 2})),
        (
            "add_link",
            json!({"block": 2, "words": "starter", "post_id": 2}),
        ),
    ] {
        call(&mut toolbox, tool, input).await.expect(tool);
    }
    let now = changed(toolbox);
    let before = &request.post.blocks;
    assert_eq!(now.len(), before.len());
    for (new, old) in now.iter().zip(before) {
        assert_eq!(new.kind, old.kind);
        assert_eq!(
            new.attrs.get("text").and_then(Value::as_str).map(words),
            old.attrs.get("text").and_then(Value::as_str).map(words),
        );
    }
    assert_ne!(now[2], before[2], "the link was added");
}

#[tokio::test]
async fn a_scripted_run_recovers_from_a_refused_link() {
    use crate::agent::tests::{NullSink, Scripted};

    let request = request(json!([para("Feed your starter daily.")]));
    let step = |post_id: u32| {
        json!({
            "thought": "link",
            "tool": "add_link",
            "input": {"block": 0, "words": "starter", "post_id": post_id},
            "reply": "",
        })
        .to_string()
    };
    let unlisted = step(9);
    let listed = step(2);
    let done = json!({"thought": "done", "tool": "done", "input": {}, "reply": "Linked one post."})
        .to_string();
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let provider = Scripted::new(&[&unlisted, &listed, &done]);
        let out = run(harness, &provider, None, &NullSink, "scripted", &request)
            .await
            .expect("runs");
        assert_eq!((out.total_ops, out.valid_ops), (2, 1));
        assert_eq!(out.agent.reply, "Linked one post.");
        let SeoOutcome::Changed { blocks: now, .. } = out.outcome else {
            panic!("no repair recorded");
        };
        assert_eq!(
            now,
            blocks(json!([para(
                "Feed your <a href=\"/post/2?a=1&amp;b=2\">starter</a> daily."
            )]))
        );
    }
}
