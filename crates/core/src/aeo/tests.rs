use serde_json::{json, Value};

use super::*;

const TITLE: &str = "How fast is Vyasa?";
/// 46 words, facts from the title and block 0.
const ANSWER: &str = "Vyasa serves a page in 12 ms on a small server, because it keeps every rendered page in memory and only builds it again when an editor changes the post, the theme or the menu, so most visitors never wait for the database at all today.";
const ENTRY: &str =
    "How long Vyasa needs to serve a page, 12 ms on a small server, and what keeps it fast.";

fn doc(blocks: &Value) -> BlockDocument {
    BlockDocument::from_json(json!({"schema_version": 1, "blocks": blocks})).expect("document")
}

fn base() -> BlockDocument {
    doc(&json!([
        {"kind": "paragraph", "attrs": {"text": "Vyasa serves a page in <b>12 ms</b>."}},
        {"kind": "table", "attrs": {"rows": [["PostgreSQL", "16.2"], ["Requests", "1,000"]]}},
        {"kind": "separator", "attrs": {}},
        {"kind": "code", "attrs": {"code": "vyasa --cache"}}
    ]))
}

fn question(q: &str, a: &str) -> Value {
    json!({"kind": "details", "attrs": {"summary": q}, "children": [
        {"kind": "paragraph", "attrs": {"text": a}}]})
}

fn questions() -> Vec<Value> {
    vec![
        question(
            "How fast is a page?",
            "A page of Vyasa is served in 12 ms, which few people can notice.",
        ),
        question(
            "Which database does it use?",
            "It uses PostgreSQL 16.2, and it answered 1000 requests in the same test.",
        ),
        question(
            "How do I turn on the cache?",
            "Start the server with the `cache` flag and it does the rest alone.",
        ),
    ]
}

fn faq(questions: &[Value]) -> Value {
    let mut children = vec![json!({"kind": "heading", "attrs": {"level": 2, "text": "Questions"}})];
    children.extend_from_slice(questions);
    json!({"kind": "group", "attrs": {"role": "faq"}, "children": children})
}

fn paragraph(text: &str) -> Value {
    json!({"kind": "paragraph", "attrs": {"text": text}})
}

/// The base with blocks around it.
fn with(before: Option<Value>, after: Option<Value>) -> BlockDocument {
    let one = |v: Option<Value>| v.map(|v| doc(&json!([v])).blocks).unwrap_or_default();
    let mut blocks = one(before);
    blocks.extend(base().blocks);
    blocks.extend(one(after));
    BlockDocument::new(blocks)
}

fn sources() -> Sources {
    Sources {
        answer: vec![0],
        questions: vec![0, 1, 3],
        entry_text: vec![0],
    }
}

fn run(content: &BlockDocument, meta: &Value, sources: &Sources) -> Vec<Problem> {
    let base = base();
    let post = Post {
        title: TITLE,
        content: &base,
        meta: &json!({"seo_title": "Speed"}),
    };
    check(post, content, meta, sources)
}

fn run_answer(text: &str) -> Vec<Problem> {
    run(
        &with(Some(paragraph(text)), None),
        &json!({"seo_title": "Speed"}),
        &sources(),
    )
}

fn run_faq(questions: &[Value], sources: &Sources) -> Vec<Problem> {
    run(
        &with(None, Some(faq(questions))),
        &json!({"seo_title": "Speed"}),
        sources,
    )
}

fn run_entry(text: &Value) -> Vec<Problem> {
    run(
        &base(),
        &json!({"seo_title": "Speed", "llms_text": text}),
        &sources(),
    )
}

fn unknown_fact(part: Part, fact: &str) -> Problem {
    Problem::UnknownFact {
        part,
        fact: fact.to_owned(),
    }
}

#[test]
fn a_good_proposal_passes_whole_and_in_parts() {
    let meta = json!({"seo_title": "Speed", "llms_text": ENTRY});
    let whole = with(Some(paragraph(ANSWER)), Some(faq(&questions())));
    assert_eq!(run(&whole, &meta, &sources()), []);
    assert_eq!(run_answer(ANSWER), []);
    assert_eq!(run_faq(&questions(), &sources()), []);
    assert_eq!(run_entry(&json!(ENTRY)), []);
}

#[test]
fn a_changed_word_fails_the_insert_check() {
    let added = || with(Some(paragraph(ANSWER)), Some(faq(&questions())));
    let changed = [
        // A word.
        {
            let mut d = added();
            d.blocks[1].attrs = json!({"text": "Vyasa serves a page in <b>11 ms</b>."});
            d
        },
        // Two blocks swapped.
        {
            let mut d = added();
            d.blocks.swap(1, 2);
            d
        },
        // A block gone.
        {
            let mut d = added();
            d.blocks.remove(3);
            d
        },
        // A second paragraph beside the answer.
        {
            let mut d = added();
            d.blocks.insert(0, d.blocks[0].clone());
            d
        },
        // An answer that is not a paragraph.
        with(Some(json!({"kind": "separator", "attrs": {}})), None),
        // Fewer blocks than the post.
        BlockDocument::new(Vec::new()),
    ];
    for d in &changed {
        assert_eq!(inserted(&base(), d), Err(Problem::PostChanged));
    }
    let meta = json!({"seo_title": "Slow"});
    assert_eq!(
        run(&base(), &meta, &sources()),
        [Problem::MetaChanged("seo_title".into())]
    );
    assert_eq!(
        check_meta(&json!({}), &json!({"new": 1})),
        Err(Problem::MetaChanged("new".into()))
    );
    assert_eq!(
        check_meta(&json!({}), &json!(null)),
        Err(Problem::MetaNotObject)
    );
}

#[test]
fn a_post_that_ends_in_an_faq_can_still_get_an_answer() {
    let base = with(None, Some(faq(&questions())));
    let mut changed = base.clone();
    changed
        .blocks
        .insert(0, Block::new(BlockKind::Paragraph, json!({"text": ANSWER})));
    let added = inserted(&base, &changed).expect("only an answer");
    assert_eq!(added.answer, changed.blocks.first());
    assert_eq!(added.faq, None);
}

#[test]
fn a_number_not_in_the_post_is_refused() {
    let part = Part::Answer;
    for (from, to, fact) in [
        ("12 ms", "13 ms", "13"),
        ("a small server", "Vyasa 0.5.1", "0.5.1"),
        ("the database", "Redis", "Redis"),
        ("the database", "`redis`", "redis"),
        // In the post, but not in the block the answer names.
        ("the database", "PostgreSQL", "PostgreSQL"),
    ] {
        assert_eq!(
            run_answer(&ANSWER.replace(from, to)),
            [unknown_fact(part, fact)],
            "{to}"
        );
    }
    // A question's answer stands in its one block; the title is no help.
    let wrong_block = Sources {
        questions: vec![0, 0, 3],
        ..sources()
    };
    assert_eq!(
        run_faq(&questions(), &wrong_block),
        ["PostgreSQL", "16.2", "1000"].map(|f| unknown_fact(Part::Question(1), f))
    );
    let mut asked = questions();
    asked[0]["attrs"]["summary"] = json!("Is it faster than WordPress?");
    assert_eq!(
        run_faq(&asked, &sources()),
        [unknown_fact(Part::Question(0), "WordPress")]
    );
    assert_eq!(
        run_entry(&json!(ENTRY.replace("12", "9"))),
        [unknown_fact(Part::EntryText, "9")]
    );
}

#[test]
fn every_part_names_a_block_with_text() {
    // None, one that does not exist, and a separator.
    for named in [vec![], vec![0, 9], vec![2]] {
        let sources = Sources {
            answer: named,
            ..sources()
        };
        assert_eq!(
            run(
                &with(Some(paragraph(ANSWER)), None),
                &json!({"seo_title": "Speed"}),
                &sources
            ),
            [Problem::Source(Part::Answer)]
        );
    }
    let short = Sources {
        questions: vec![0, 1],
        ..sources()
    };
    assert_eq!(
        run_faq(&questions(), &short),
        [Problem::Source(Part::Question(2))]
    );
}

#[test]
fn lengths_are_kept() {
    let length = |part, found, allowed| Problem::Length {
        part,
        found,
        allowed,
    };
    assert_eq!(
        run_answer("Vyasa is fast."),
        [length(Part::Answer, 3, ANSWER_WORDS)]
    );
    assert_eq!(
        run_answer(&format!("{ANSWER} {ANSWER}")),
        [length(Part::Answer, 92, ANSWER_WORDS)]
    );
    let mut brief = questions();
    brief[2] = question("Is it on?", "Yes, it is.");
    assert_eq!(
        run_faq(&brief, &sources()),
        [length(Part::Question(2), 3, FAQ_ANSWER_WORDS)]
    );
    assert_eq!(
        run_faq(&questions()[..2], &sources()),
        [Problem::QuestionCount(2)]
    );
    assert_eq!(
        run_entry(&json!("How fast it is.")),
        [length(Part::EntryText, 15, ENTRY_TEXT_CHARS)]
    );
}

#[test]
fn parts_are_plain_text_in_the_agreed_shape() {
    let answer = [Problem::Shape(Part::Answer)];
    assert_eq!(
        run_answer(&ANSWER.replace("memory", "<a href=\"/x\">memory</a>")),
        answer
    );
    assert_eq!(run_answer(&ANSWER.replace(", the", ",\nthe")), answer);
    let extra = json!({"kind": "paragraph", "attrs": {"text": ANSWER, "align": "center"}});
    assert_eq!(
        run(
            &with(Some(extra), None),
            &json!({"seo_title": "Speed"}),
            &sources()
        ),
        answer
    );
    let mut two = questions();
    two[1]["children"] = json!([paragraph("One."), paragraph("Two.")]);
    assert_eq!(
        run_faq(&two, &sources()),
        [Problem::Shape(Part::Question(1))]
    );
    for text in [json!("a\nb"), json!("<b>x</b>"), json!(7), Value::Null] {
        assert_eq!(run_entry(&text), [Problem::Shape(Part::EntryText)]);
    }
    // The heading: another level, and none at all.
    let base = base();
    let post = Post {
        title: TITLE,
        content: &base,
        meta: &json!({}),
    };
    let mut group = doc(&json!([faq(&questions())])).blocks.remove(0);
    group.children[0].attrs = json!({"level": 3, "text": "Questions"});
    assert_eq!(
        check_faq(post, &group, &sources().questions),
        [Problem::Shape(Part::FaqHeading)]
    );
    group.children.clear();
    assert_eq!(check_faq(post, &group, &[]), [Problem::QuestionCount(0)]);
}

#[test]
fn a_post_without_spaces_between_words_is_not_supported() {
    let base = doc(&json!([paragraph("これは日本語の記事です。")]));
    let post = Post {
        title: "記事",
        content: &base,
        meta: &json!({}),
    };
    assert_eq!(
        check(post, &base, &json!({}), &Sources::default()),
        [Problem::UnsupportedLanguage]
    );
}

#[test]
fn an_invalid_document_is_refused() {
    let mut content = with(Some(paragraph(ANSWER)), None);
    let bad = Block::new(BlockKind::Heading, json!({"level": 99, "text": "x"}));
    content.blocks.push(bad.clone());
    let base = {
        let mut base = base();
        base.blocks.push(bad);
        base
    };
    let post = Post {
        title: TITLE,
        content: &base,
        meta: &json!({}),
    };
    let problems = check(post, &content, &json!({}), &sources());
    assert!(
        matches!(problems.as_slice(), [Problem::Invalid(_)]),
        "{problems:?}"
    );
}

#[test]
fn problems_tell_the_model_what_to_do() {
    let length = |part| Problem::Length {
        part,
        found: 3,
        allowed: 10..=60,
    };
    for (problem, says) in [
        (Problem::UnsupportedLanguage, "without spaces"),
        (Problem::PostChanged, "exactly as it is"),
        (Problem::MetaChanged("slug".into()), "`slug`"),
        (Problem::Shape(Part::FaqHeading), "the FAQ heading must be"),
        (
            Problem::QuestionCount(2),
            "3 to 5 questions, this one has 2",
        ),
        (
            length(Part::Question(1)),
            "question 2 has 3 words, it needs 10 to 60",
        ),
        (length(Part::EntryText), "the entry text has 3 characters"),
        (
            unknown_fact(Part::Answer, "13"),
            "`13` in the direct answer",
        ),
        (Problem::Source(Part::Answer), "must name a block"),
        (Problem::Invalid("why".into()), "not valid: why"),
    ] {
        assert!(problem.to_string().contains(says), "{problem}");
    }
}
