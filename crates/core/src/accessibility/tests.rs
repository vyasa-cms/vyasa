use serde_json::json;

use super::*;

fn doc(blocks: &Value) -> BlockDocument {
    BlockDocument::from_json(json!({"schema_version": 1, "blocks": blocks})).unwrap()
}

fn fault(rule: Rule, path: &[usize], link: Option<usize>) -> Fault {
    Fault {
        rule,
        path: path.to_vec(),
        link,
    }
}

fn settle(rule: Rule, path: &[usize], link: Option<usize>, answer: Answer) -> Settled {
    Settled {
        fault: fault(rule, path, link),
        answer,
    }
}

fn page(content: &BlockDocument) -> Page<'_> {
    Page {
        title: "Backups",
        slug: "backups",
        excerpt: "",
        status: "draft",
        meta: &Value::Null,
        content,
    }
}

/// Applies the answers and compares the page before and after.
fn repair(base: &BlockDocument, settled: &[Settled]) -> (BlockDocument, Vec<Problem>) {
    let after = apply(base, settled).unwrap();
    let problems = check_repaired(&page(base), &page(&after), settled);
    (after, problems)
}

fn levels(doc: &BlockDocument) -> Vec<u8> {
    doc.blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Heading)
        .map(level)
        .collect()
}

fn headings(levels: &[u8]) -> BlockDocument {
    let blocks: Vec<Value> = levels
        .iter()
        .map(|level| json!({"kind": "heading", "attrs": {"level": level, "text": "Part"}}))
        .collect();
    doc(&json!(blocks))
}

#[test]
fn a_clean_page_has_no_faults() {
    let page = doc(&json!([
        {"kind": "heading", "attrs": {"level": 2, "text": "Restore"}},
        {"kind": "heading", "attrs": {"level": 3, "text": "By hand"}},
        {"kind": "paragraph", "attrs": {"text": "See <a href=\"/a\">the restore guide</a>."}},
        {"kind": "image", "attrs": {"url": "https://x.test/a.png", "alt": "A disk"}},
        {"kind": "table", "attrs": {"header": ["Day"], "rows": [["Monday"]]}},
        {"kind": "html", "attrs": {"html": "<img src=\"https://x.test/a.png\"><a href=\"/\">here</a>"}}
    ]));
    assert_eq!(faults(&page), []);
    assert_eq!(heading_repairs(&page), []);
}

#[test]
fn every_rule_names_its_block() {
    let page = doc(&json!([
        {"kind": "heading", "attrs": {"level": 3, "text": "Restore"}},
        {"kind": "image", "attrs": {"mediaId": 4, "alt": " "}},
        {"kind": "table", "attrs": {"header": [], "rows": [["Monday"]]}},
        {"kind": "group", "children": [
            {"kind": "media_text", "attrs": {"url": "https://x.test/a.png", "text": "One"}},
            {"kind": "paragraph", "attrs": {
                "text": "<a href=\"/a\">the guide</a> or <a href=\"/b\">Click <b>here</b></a>"
            }},
            {"kind": "button", "attrs": {"label": "Read more", "href": "/c"}},
            {"kind": "heading", "attrs": {"level": 5, "text": "Deep"}}
        ]}
    ]));
    assert_eq!(
        faults(&page),
        [
            fault(Rule::SkippedHeading, &[0], None),
            fault(Rule::MissingAlt, &[1], None),
            fault(Rule::TableWithoutHeader, &[2], None),
            fault(Rule::MissingAlt, &[3, 0], None),
            fault(Rule::VagueLink, &[3, 1], Some(1)),
            fault(Rule::VagueLink, &[3, 2], Some(0)),
            fault(Rule::SkippedHeading, &[3, 3], None),
        ]
    );
}

#[test]
fn a_decorative_image_is_no_fault() {
    let page = doc(&json!([
        {"kind": "image", "attrs": {"url": "https://x.test/a.png", "decorative": true}},
        {"kind": "media_text", "attrs": {"url": "https://x.test/a.png", "decorative": true}}
    ]));
    assert_eq!(faults(&page), []);
}

#[test]
fn a_layout_table_is_no_fault() {
    let page = doc(&json!([
        {"kind": "table", "attrs": {"rows": [["Left", "Right"]], "layout": true}}
    ]));
    assert_eq!(faults(&page), []);
}

#[test]
fn repaired_headings_are_in_order_and_change_no_words() {
    for (before, wanted) in [
        (vec![3, 3], vec![2, 2]),
        (vec![2, 4, 4, 3], vec![2, 3, 3, 3]),
        (vec![4, 4, 3, 4], vec![2, 2, 2, 3]),
        (vec![2, 3, 4, 4, 3, 2, 3], vec![2, 3, 4, 4, 3, 2, 3]),
        (vec![2, 4, 5], vec![2, 3, 4]),
        (vec![6, 2, 6], vec![2, 2, 3]),
    ] {
        let base = headings(&before);
        let repairs = heading_repairs(&base);
        let (after, problems) = repair(&base, &repairs);
        assert_eq!(levels(&after), wanted);
        assert_eq!(problems, [], "{before:?}");
        assert_eq!(faults(&after), []);
    }
}

#[test]
fn the_library_fills_only_images_without_a_text() {
    let base = doc(&json!([
        {"kind": "image", "attrs": {"mediaId": 1}},
        {"kind": "image", "attrs": {"mediaId": 1, "alt": "Mine"}},
        {"kind": "image", "attrs": {"mediaId": 1, "decorative": true}},
        {"kind": "image", "attrs": {"mediaId": 2}}
    ]));
    let library = HashMap::from([(1, "A disk".to_owned()), (2, " ".to_owned())]);
    let repairs = library_alt_repairs(&base, &library);
    assert_eq!(
        repairs,
        [settle(
            Rule::MissingAlt,
            &[0],
            None,
            Answer::Alt("A disk".into())
        )]
    );
    assert_eq!(repair(&base, &repairs).1, []);
}

#[test]
fn a_repair_changes_only_its_block() {
    let base = doc(&json!([
        {"kind": "paragraph", "attrs": {
            "text": "<a href=\"/a\">Here</a> is the restore guide, and <a href=\"/b\">here</a> the plan &amp; costs."
        }},
        {"kind": "heading", "attrs": {"level": 4, "text": "Restore"}},
        {"kind": "image", "attrs": {"url": "https://x.test/a.png", "caption": "Our disks"}},
        {"kind": "image", "attrs": {"url": "https://x.test/b.png", "alt": ""}},
        {"kind": "table", "attrs": {"rows": [["Day", "Task"], ["Monday", "Copy"]]}},
        {"kind": "table", "attrs": {"rows": [["Monday", "Copy"]], "header": []}},
        {"kind": "table", "attrs": {"rows": [["Left"]]}},
        {"kind": "button", "attrs": {"label": "Read more", "href": "/c"}}
    ]));
    let settled = [
        settle(
            Rule::VagueLink,
            &[0],
            Some(0),
            Answer::MoveLink("restore guide".into()),
        ),
        settle(
            Rule::VagueLink,
            &[0],
            Some(1),
            Answer::LinkWords("Plan & costs".into()),
        ),
        settle(Rule::SkippedHeading, &[1], None, Answer::Level(2)),
        settle(
            Rule::MissingAlt,
            &[2],
            None,
            Answer::Alt("Two disks on a desk".into()),
        ),
        settle(Rule::MissingAlt, &[3], None, Answer::Decorative),
        settle(Rule::TableWithoutHeader, &[4], None, Answer::FirstRow),
        settle(
            Rule::TableWithoutHeader,
            &[5],
            None,
            Answer::Header(vec!["Day".into(), "Task".into()]),
        ),
        settle(Rule::TableWithoutHeader, &[6], None, Answer::Layout),
        settle(
            Rule::VagueLink,
            &[7],
            Some(0),
            Answer::LinkWords("See the prices".into()),
        ),
    ];
    for one in &settled {
        let (after, problems) = repair(&base, std::slice::from_ref(one));
        // A new header or label elsewhere is not looked at here: the page
        // still has its other faults, and only those.
        assert_eq!(problems, [], "{one:?}");
        for (index, (old, new)) in base.blocks.iter().zip(&after.blocks).enumerate() {
            assert_eq!(old == new, one.fault.path != [index], "{one:?}");
        }
    }
    let (after, problems) = repair(&base, &settled);
    assert_eq!(problems, []);
    assert_eq!(faults(&after), []);
    assert_eq!(
        after.blocks[0].attrs["text"],
        "Here is the <a href=\"/a\">restore guide</a>, and <a href=\"/b\">Plan &amp; costs</a> the plan &amp; costs."
    );
}

#[test]
fn a_change_outside_the_repair_is_refused() {
    let base = doc(&json!([
        {"kind": "paragraph", "attrs": {"text": "Go <a href=\"/a\">here</a> now."}},
        {"kind": "table", "attrs": {"rows": [["Day"], ["Monday"]]}}
    ]));
    let settled = [
        settle(
            Rule::VagueLink,
            &[0],
            Some(0),
            Answer::LinkWords("to the guide".into()),
        ),
        settle(Rule::TableWithoutHeader, &[1], None, Answer::FirstRow),
    ];
    let good = apply(&base, &settled).unwrap();
    for (block, key, value) in [
        (
            0,
            "text",
            json!("Go <a href=\"/a\">to the guide</a> later."),
        ),
        (0, "align", json!("center")),
        (1, "rows", json!([["Tuesday"]])),
        (1, "header", json!(["Date"])),
    ] {
        let mut after = good.clone();
        after.blocks[block].attrs[key] = value;
        let problems = check_repaired(&page(&base), &page(&after), &settled);
        assert_eq!(problems, [Problem::Changed("content")], "{key}");
    }
    let renamed = Page {
        title: "Copies",
        ..page(&good)
    };
    assert_eq!(
        check_repaired(&page(&base), &renamed, &settled),
        [Problem::Changed("title")]
    );
}

#[test]
fn a_changed_target_is_refused() {
    let base = doc(&json!([
        {"kind": "paragraph", "attrs": {"text": "Go <a href=\"/a\">here</a> now."}}
    ]));
    let settled = [settle(
        Rule::VagueLink,
        &[0],
        Some(0),
        Answer::LinkWords("to the guide".into()),
    )];
    let mut after = apply(&base, &settled).unwrap();
    after.blocks[0].attrs["text"] = json!("Go <a href=\"/b\">to the guide</a> now.");
    let problems = check_repaired(&page(&base), &page(&after), &settled);
    assert!(problems.contains(&Problem::TargetsChanged), "{problems:?}");
}

#[test]
fn a_link_moves_only_onto_words_that_are_there_once() {
    let base = doc(&json!([
        {"kind": "paragraph", "attrs": {
            "text": "The guide, the plan and the plan: <a href=\"/a\">here</a>, <a href=\"/b\">prices</a>, the end."
        }},
        {"kind": "button", "attrs": {"label": "Here", "href": "/c"}}
    ]));
    let check = |path: usize, words: &str| {
        let one = settle(
            Rule::VagueLink,
            &[path],
            Some(0),
            Answer::MoveLink(words.into()),
        );
        check_answer(&base, &one, &Sources::default())
    };
    assert_eq!(check(0, "The guide"), []);
    assert_eq!(
        check(0, "the plan"),
        [Problem::WordsNotUnique("the plan".into())]
    );
    assert_eq!(
        check(0, "the price"),
        [Problem::WordsNotFound("the price".into())]
    );
    assert_eq!(
        check(0, "prices"),
        [Problem::WordsNotFound("prices".into())]
    );
    assert_eq!(check(0, "the end"), [Problem::LinksOutOfOrder]);
    assert_eq!(check(1, "the end"), [Problem::ButtonCannotMove]);
}

#[test]
fn link_words_are_checked() {
    let base = doc(&json!([
        {"kind": "paragraph", "attrs": {"text": "Go <a href=\"/a\">here</a> now."}}
    ]));
    let check = |words: &str| {
        let one = settle(
            Rule::VagueLink,
            &[0],
            Some(0),
            Answer::LinkWords(words.into()),
        );
        let sources = Sources {
            target_title: "Upgrade to 0.4.1",
            ..Sources::default()
        };
        check_answer(&base, &one, &sources)
    };
    assert_eq!(check("how to upgrade to 0.4.1"), []);
    assert_eq!(
        check("how to upgrade to 0.4.2"),
        [Problem::UnknownFact("0.4.2".into())]
    );
    assert_eq!(
        check("Read more …"),
        [Problem::StillVague("Read more …".into())]
    );
    assert_eq!(check(" "), [Problem::Blank]);
    assert_eq!(check("the\nguide"), [Problem::NotOneLine]);
    assert_eq!(check("how to <b>upgrade</b>"), [Problem::Markup]);
}

#[test]
fn two_links_with_the_same_words_need_the_same_target() {
    let page_with = |second: &str| {
        doc(&json!([
            {"kind": "paragraph", "attrs": {"text": "Go <a href=\"/a\">here</a> now."}},
            {"kind": "paragraph", "attrs": {
                "text": format!("Read <a href=\"{second}\">The guide</a> first.")
            }}
        ]))
    };
    let settled = [settle(
        Rule::VagueLink,
        &[0],
        Some(0),
        Answer::LinkWords("the guide".into()),
    )];
    assert_eq!(repair(&page_with("/a"), &settled).1, []);
    assert_eq!(
        repair(&page_with("/b"), &settled).1,
        [Problem::SameWords("the guide".into())]
    );
}

#[test]
fn an_image_without_facts_gets_no_alt() {
    let base = doc(&json!([{"kind": "image", "attrs": {"mediaId": 1}}]));
    let check = |file_name: &str, library_caption: &str| {
        let one = settle(
            Rule::MissingAlt,
            &[0],
            None,
            Answer::Alt("A disk on a desk".into()),
        );
        let sources = Sources {
            library_caption,
            file_name,
            ..Sources::default()
        };
        check_answer(&base, &one, &sources)
    };
    for name in [
        "",
        "IMG_2041.jpg",
        "20261223-101500.png",
        "Screenshot 2026-12-23.png",
        "3f2a9c0d-11aa-4bbb-8ccc-0123456789ab.webp",
    ] {
        assert_eq!(check(name, ""), [Problem::ImageWithoutFacts], "{name}");
    }
    assert_eq!(check("IMG_2041.jpg", "Our disks"), []);
    assert_eq!(check("backup-disk.jpg", ""), []);
}

#[test]
fn an_alt_that_repeats_the_caption_is_refused() {
    let base = doc(&json!([
        {"kind": "image", "attrs": {"mediaId": 1, "caption": "Our <b>disks</b>."}}
    ]));
    let check = |alt: &str| {
        let one = settle(Rule::MissingAlt, &[0], None, Answer::Alt(alt.into()));
        let sources = Sources {
            file_name: "backup-disk.jpg",
            ..Sources::default()
        };
        check_answer(&base, &one, &sources)
    };
    assert_eq!(check("our disks"), [Problem::AltIsCaption]);
    assert_eq!(check("Backup disk"), [Problem::AltIsFileName]);
    assert_eq!(check("backup-disk.jpg"), [Problem::AltIsFileName]);
    assert_eq!(check("Two disks on a desk"), []);
    assert_eq!(check(&"a".repeat(126)), [Problem::AltTooLong(126)]);
}

#[test]
fn the_first_row_moves_and_no_cell_is_lost() {
    let base = doc(&json!([
        {"kind": "table", "attrs": {
            "rows": [["Day", "<a href=\"/t\">Task</a>"], ["Monday", "<a href=\"/c\">here</a>"]]
        }}
    ]));
    let settled = [
        settle(Rule::TableWithoutHeader, &[0], None, Answer::FirstRow),
        settle(
            Rule::VagueLink,
            &[0],
            Some(1),
            Answer::LinkWords("Copy".into()),
        ),
    ];
    assert_eq!(check_answer(&base, &settled[0], &Sources::default()), []);
    let (after, problems) = repair(&base, &settled);
    assert_eq!(problems, []);
    assert_eq!(
        after.blocks[0].attrs,
        json!({
            "header": ["Day", "<a href=\"/t\">Task</a>"],
            "rows": [["Monday", "<a href=\"/c\">Copy</a>"]]
        })
    );
}

#[test]
fn a_header_names_every_column_once() {
    let check = |rows: Value, answer: Answer| {
        let base = doc(&json!([{"kind": "table", "attrs": {"rows": rows}}]));
        let one = settle(Rule::TableWithoutHeader, &[0], None, answer);
        check_answer(&base, &one, &Sources::default())
    };
    let names = |names: &[&str]| Answer::Header(names.iter().map(ToString::to_string).collect());
    let rows = json!([["Monday"], ["Tuesday", "Copy"]]);
    assert_eq!(check(rows.clone(), names(&["Day", "Task"])), []);
    assert_eq!(
        check(rows.clone(), names(&["Day"])),
        [Problem::HeaderCount {
            names: 1,
            columns: 2
        }]
    );
    assert_eq!(
        check(rows.clone(), names(&["Day", " "])),
        [Problem::HeaderBlank(1)]
    );
    assert_eq!(
        check(rows.clone(), names(&["Day", "day"])),
        [Problem::HeaderTwice("day".into())]
    );
    assert_eq!(
        check(rows, Answer::FirstRow),
        [Problem::HeaderCount {
            names: 1,
            columns: 2
        }]
    );
    assert_eq!(
        check(json!([["Day"]]), Answer::FirstRow),
        [Problem::OnlyOneRow]
    );
}

#[test]
fn an_answer_needs_its_fault() {
    let base = doc(&json!([
        {"kind": "image", "attrs": {"mediaId": 1}},
        {"kind": "image", "attrs": {"mediaId": 1, "alt": "Mine"}}
    ]));
    let alt = |path: usize| {
        settle(
            Rule::MissingAlt,
            &[path],
            None,
            Answer::Alt("A disk".into()),
        )
    };
    let layout = settle(Rule::MissingAlt, &[0], None, Answer::Layout);
    assert_eq!(apply(&base, &[alt(1)]), Err(Problem::NoSuchFault));
    assert_eq!(apply(&base, &[alt(9)]), Err(Problem::NoSuchFault));
    assert_eq!(
        apply(&base, &[alt(0), alt(0)]),
        Err(Problem::AlreadySettled)
    );
    assert_eq!(
        apply(&base, &[layout]),
        Err(Problem::WrongAnswer(Rule::MissingAlt))
    );
}

#[test]
fn an_image_left_for_a_person_stays_a_fault() {
    let base = doc(&json!([{"kind": "image", "attrs": {"mediaId": 1}}]));
    let settled = [settle(Rule::MissingAlt, &[0], None, Answer::NoFacts)];
    let (after, problems) = repair(&base, &settled);
    assert_eq!(after, base);
    assert_eq!(problems, []);
}

#[test]
fn a_fault_leads_to_its_link_and_its_rows() {
    let page = doc(&json!([
        {"kind": "table", "attrs": {"rows": [["<b>Day</b>", "Size"], ["Monday", "4 GB"]]}},
        {"kind": "group", "children": [{"kind": "paragraph", "attrs": {
            "text": "<a href=\"/a\">the guide</a> or <a href=\"/b\">Click <b>here</b></a>"
        }}]}
    ]));
    let link = fault(Rule::VagueLink, &[1, 0], Some(1));
    let wanted = LinkText {
        words: "Click here".into(),
        target: "/b".into(),
    };
    assert_eq!(faulty_link(&page, &link), Some(wanted));
    let table = fault(Rule::TableWithoutHeader, &[0], None);
    assert_eq!(faulty_link(&page, &table), None);
    let block = faulty_block(&page, &table).unwrap();
    assert_eq!(table_rows(block, 1), [["Day", "Size"]]);
    assert_eq!(
        faulty_block(&page, &fault(Rule::MissingAlt, &[7], None)),
        None
    );
}
