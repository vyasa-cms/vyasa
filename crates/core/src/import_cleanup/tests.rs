use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::*;
use crate::block::{Block, BlockKind};

fn p(text: &str) -> Block {
    Block::new(BlockKind::Paragraph, json!({ "text": text }))
}

fn run(blocks: &[Block], repairs: &[Repair]) -> Cleaned {
    apply(blocks, repairs, &Addresses::default())
}

fn shape(blocks: &[Block]) -> Vec<(BlockKind, Value)> {
    blocks.iter().map(|b| (b.kind, b.attrs.clone())).collect()
}

fn image(attrs: Value) -> Block {
    Block::new(BlockKind::Image, attrs)
}

#[test]
fn a_wholly_bold_paragraph_becomes_a_heading() {
    let out = run(
        &[p("<strong>Opening <em>hours</em></strong>"), p("We open.")],
        &[Repair::FakeHeading { block: 0, level: 2 }],
    );
    assert_eq!(
        shape(&out.blocks)[0],
        (
            BlockKind::Heading,
            json!({"level": 2, "text": "Opening <em>hours</em>"})
        )
    );
    assert!(out.left.is_empty());
}

#[test]
fn bold_inside_a_sentence_is_no_heading() {
    for text in [
        "<b>Note</b> we close <b>early</b>",
        "We are <strong>open</strong>",
    ] {
        let out = run(&[p(text)], &[Repair::FakeHeading { block: 0, level: 2 }]);
        assert_eq!(out.blocks[0].kind, BlockKind::Paragraph, "{text}");
        assert_eq!(out.left.len(), 1);
    }
}

#[test]
fn typed_lines_become_a_list_without_their_marks() {
    let out = run(
        &[p("- eggs<br>- <a href=\"/m\">milk</a>"), p("• flour")],
        &[Repair::List {
            first: 0,
            last: 1,
            ordered: false,
        }],
    );
    assert_eq!(out.blocks.len(), 1);
    assert_eq!(out.blocks[0].attrs, json!({"ordered": false}));
    assert_eq!(
        shape(&out.blocks[0].children),
        shape(&[p("eggs"), p("<a href=\"/m\">milk</a>"), p("flour")])
    );
}

#[test]
fn numbered_lines_make_an_ordered_list_only_when_they_count_from_one() {
    let ordered = |text| {
        run(
            &[p(text)],
            &[Repair::List {
                first: 0,
                last: 0,
                ordered: true,
            }],
        )
    };
    assert_eq!(ordered("1. one<br>2) two").blocks[0].kind, BlockKind::List);
    // A year or a section number is a word of the post, not a mark.
    assert_eq!(
        ordered("1998. A year<br>1999. Another").blocks[0].kind,
        BlockKind::Paragraph
    );
    assert_eq!(
        ordered("2. two<br>3. three").blocks[0].kind,
        BlockKind::Paragraph
    );
}

#[test]
fn a_line_without_a_mark_or_with_half_a_tag_is_no_list() {
    for text in [
        "- eggs<br>and more",
        "-5 degrees<br>-6 degrees",
        "- <em>a<br>- b</em>",
        "- only",
    ] {
        let out = run(
            &[p(text)],
            &[Repair::List {
                first: 0,
                last: 0,
                ordered: false,
            }],
        );
        assert_eq!(out.blocks[0].kind, BlockKind::Paragraph, "{text}");
    }
}

#[test]
fn loose_code_keeps_its_line_breaks_and_characters() {
    let out = run(
        &[p("if a &lt; b &amp;&amp; c {<br>&nbsp;&nbsp;go();"), p("}")],
        &[Repair::Code { first: 0, last: 1 }],
    );
    assert_eq!(
        shape(&out.blocks),
        vec![(
            BlockKind::Code,
            json!({"code": "if a < b && c {\n  go();\n}"})
        )]
    );
}

#[test]
fn a_paragraph_with_a_link_is_not_turned_into_code() {
    let out = run(
        &[p("see <a href=\"/x\">x</a>")],
        &[Repair::Code { first: 0, last: 0 }],
    );
    assert_eq!(out.blocks[0].kind, BlockKind::Paragraph);
}

#[test]
fn button_shortcodes_become_buttons() {
    let out = run(
        &[p("[button url=\"https://a.example/b\"]Book[/button]")],
        &[Repair::Shortcode { first: 0, last: 0 }],
    );
    assert_eq!(out.blocks[0].kind, BlockKind::Buttons);
    assert_eq!(
        out.blocks[0].children[0].attrs,
        json!({"label": "Book", "href": "https://a.example/b"})
    );
    assert!(out.left.is_empty(), "{:?}", out.left);
}

#[test]
fn a_caption_shortcode_over_three_blocks_becomes_the_image_caption() {
    let out = run(
        &[
            p("[caption id=\"a\" width=\"3\"]"),
            image(json!({"url": "/c.jpg", "alt": ""})),
            p("Our cat[/caption]"),
        ],
        &[Repair::Shortcode { first: 0, last: 2 }],
    );
    assert_eq!(
        shape(&out.blocks),
        vec![(
            BlockKind::Image,
            json!({"url": "/c.jpg", "alt": "", "caption": "Our cat"})
        )]
    );
}

#[test]
fn an_unknown_shortcode_stays_and_is_reported() {
    let blocks = [p("Order: [price_list id=\"3\"]"), p("[gallery]")];
    let out = run(&blocks, &[Repair::Shortcode { first: 0, last: 0 }]);
    assert_eq!(shape(&out.blocks), shape(&blocks));
    let at: Vec<usize> = out.left.iter().map(|l| l.block).collect();
    assert_eq!(at, vec![0, 1]);
}

#[test]
fn brackets_in_prose_and_shortcodes_in_code_are_not_reported() {
    let code = Block::new(
        BlockKind::Code,
        json!({"code": "[button url=\"x\"]y[/button]"}),
    );
    let out = run(&[p("He wrote [sic] in note [1]."), code], &[]);
    assert!(out.left.is_empty(), "{:?}", out.left);
}

#[test]
fn empty_paragraphs_go_and_positions_follow() {
    let out = run(&[p("&nbsp;"), p("<br>"), p("[price_list id=\"3\"]")], &[]);
    assert_eq!(out.blocks.len(), 1);
    assert_eq!(out.left[0].block, 0);
}

#[test]
fn a_repair_out_of_range_or_over_a_used_block_is_refused() {
    let out = run(
        &[p("<b>A</b>"), p("b")],
        &[
            Repair::FakeHeading { block: 0, level: 2 },
            Repair::Code { first: 0, last: 1 },
            Repair::Code { first: 1, last: 9 },
            Repair::FakeHeading { block: 7, level: 2 },
        ],
    );
    assert_eq!(out.blocks.len(), 2);
    assert_eq!(out.blocks[0].kind, BlockKind::Heading);
    assert_eq!(out.left.len(), 3);
}

#[test]
fn an_old_address_with_an_exact_entry_is_replaced_and_others_are_reported() {
    let addresses = Addresses {
        old_site: Some("https://old.example".into()),
        map: BTreeMap::from([("https://old.example/?p=4".to_string(), "/menu".to_string())]),
        ..Addresses::default()
    };
    let button = Block::new(BlockKind::Buttons, json!({}));
    let mut button = button;
    button.children = vec![Block::new(
        BlockKind::Button,
        json!({"label": "Go", "href": "https://old.example/?p=4"}),
    )];
    let out = apply(
        &[
            p("<a href=\"https://old.example/?p=4\">menu</a> <a href=\"https://old.example/?p=4&amp;x=1\">x</a>"),
            button,
            p("<a href=\"https://old.example.org/a\">other site</a>"),
        ],
        &[],
        &addresses,
    );
    assert_eq!(
        out.blocks[0].attrs["text"],
        "<a href=\"/menu\">menu</a> <a href=\"https://old.example/?p=4&amp;x=1\">x</a>"
    );
    assert_eq!(out.blocks[1].children[0].attrs["href"], "/menu");
    assert_eq!(out.left.len(), 1, "{:?}", out.left);
    assert_eq!(out.left[0].block, 0);
}

#[test]
fn an_excerpt_may_hold_no_number_name_or_address_the_post_does_not_have() {
    let post = "We bake bread in Leeds since 2012. Write to hi@bakery.example.";
    for good in [
        "Bread baked in Leeds since 2012.",
        "Fresh bread. Write to hi@bakery.example.",
        "A bakery. Visit for bread.",
    ] {
        assert_eq!(ungrounded(good, post), None, "{good}");
    }
    for (bad, word) in [
        ("Baking since 2011.", "2011"),
        ("Bread from our York shop.", "York"),
        (
            "See https://bakery.example/menu today.",
            "https://bakery.example/menu",
        ),
        ("Open 7 days.", "7"),
        ("Write to bread@bakery.example.", "bread@bakery.example"),
    ] {
        assert_eq!(ungrounded(bad, post), Some(word.to_string()), "{bad}");
    }
}

#[test]
fn images_without_alt_are_numbered_in_reading_order() {
    let mut gallery = Block::new(BlockKind::Gallery, json!({}));
    gallery.children = vec![image(json!({"url": "/m/a/IMG_2041.jpg", "alt": ""}))];
    let blocks = [
        image(json!({"url": "/x.jpg", "alt": "Named"})),
        gallery,
        image(json!({"url": "/m/red-bicycle.jpg?w=3", "caption": "Ours"})),
        image(json!({"url": "/line.png", "alt": "", "decorative": true})),
    ];
    let found = unnamed_images(&blocks);
    assert_eq!(found.len(), 2);
    assert_eq!(
        (found[0].file.as_str(), found[0].has_facts()),
        ("IMG_2041.jpg", false)
    );
    assert_eq!(
        (found[1].file.as_str(), found[1].caption.as_deref()),
        ("red-bicycle.jpg", Some("Ours"))
    );
}

#[test]
fn an_alt_is_written_only_from_facts_and_is_not_a_copy_of_them() {
    let mut blocks = vec![
        image(json!({"url": "/IMG_1.jpg", "alt": ""})),
        image(json!({"url": "/red-bicycle.jpg", "alt": "", "caption": "Ours, parked"})),
    ];
    let post = "A day out.";
    assert!(set_alt(&mut blocks, 0, "A dog", post).is_err(), "no facts");
    for bad in [
        "",
        "Ours, parked",
        "red bicycle",
        "red-bicycle.jpg",
        "A bicycle in Paris",
        &"a ".repeat(80),
    ] {
        assert!(set_alt(&mut blocks, 1, bad, post).is_err(), "{bad}");
    }
    assert!(
        set_alt(&mut blocks, 2, "A red bicycle", post).is_err(),
        "no such image"
    );
    set_alt(&mut blocks, 1, " A parked red bicycle ", post).unwrap();
    assert_eq!(blocks[1].attrs["alt"], "A parked red bicycle");
    assert_eq!(blocks[0].attrs["alt"], "");
}

#[test]
fn the_links_of_a_post_are_the_ones_a_repair_would_move() {
    let button = Block::new(
        BlockKind::Button,
        json!({"text": "Go", "href": "https://old.example/?p=2"}),
    );
    let code = Block::new(
        BlockKind::Code,
        json!({"text": "<a href=\"https://old.example/code\">"}),
    );
    let blocks = [
        p("<a href=\"https://old.example/a?x=1&amp;y=2\">a</a> and <a href=\"/b\">b</a>"),
        button,
        code,
    ];
    assert_eq!(
        links(&blocks),
        [
            "https://old.example/a?x=1&y=2",
            "/b",
            "https://old.example/?p=2"
        ]
    );
}

#[test]
fn the_text_of_a_post_is_what_a_reader_sees() {
    let list = Block::new(
        BlockKind::List,
        json!({"ordered": false, "items": ["<em>Tea</em>", "Cake"]}),
    );
    let text = post_text(
        "Summer",
        &[
            p("We <a href=\"https://old.example/?p=1977\">open</a>."),
            list,
            image(json!({"url": "/media/2041.jpg", "caption": "The gate", "mediaId": "31"})),
        ],
    );
    for seen in ["Summer", "We open.", "Tea", "Cake", "The gate"] {
        assert!(text.contains(seen), "{seen}: {text}");
    }
    for hidden in ["<em>", "1977", "2041", "31", "false"] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }
}

#[test]
fn the_librarys_alt_is_copied_as_it_is() {
    let mut blocks = [image(
        json!({"url": "/IMG_1.jpg", "mediaId": "3", "alt": ""}),
    )];
    // The library's words are the site owner's: a camera name does not stop them.
    set_library_alt(&mut blocks, 0, " The 2019 fair ");
    assert_eq!(blocks[0].attrs["alt"], "The 2019 fair");
}

#[test]
fn a_newline_after_a_break_tag_adds_no_line_to_code() {
    let out = run(
        &[p("cd /srv<br />\nmake<br> \r\n<br>\nrun")],
        &[Repair::Code { first: 0, last: 0 }],
    );
    assert_eq!(out.blocks[0].attrs, json!({"code": "cd /srv\nmake\n\nrun"}));
}

#[test]
fn a_shortcode_keeps_its_words_as_written() {
    let button = run(
        &[p("[button url=\"/b\"] A &lt;br&gt; &amp; B [/button]")],
        &[Repair::Shortcode { first: 0, last: 0 }],
    );
    assert_eq!(
        button.blocks[0].children[0].attrs["label"],
        "A &lt;br&gt; &amp; B"
    );
    let captioned = run(
        &[
            p("[caption id=\"a\"]"),
            image(json!({"url": "/c.jpg", "alt": ""})),
            p("The &lt;main&gt; tag[/caption]"),
        ],
        &[Repair::Shortcode { first: 0, last: 2 }],
    );
    assert_eq!(captioned.blocks[0].attrs["caption"], "The &lt;main&gt; tag");
}
