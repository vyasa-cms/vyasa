use super::*;

const ADDRESS: &str = "https://example.org/blog/faster-search";

fn source() -> Source<'static> {
    Source {
        title: "Search is faster in Vyasa 0.5",
        text: "Vyasa 0.5 searches 1,000 posts in 12 ms. Ada Smith measured it with \
               PostgreSQL 16 and Node.js. The editor shows results as you type.",
        address: ADDRESS,
        request: "Name the Lisbon meetup.",
        site: "Setu Journal. We say Members, never users.",
    }
}

fn words(count: usize) -> String {
    vec!["word"; count].join(" ")
}

fn drafts() -> Drafts {
    Drafts {
        x: format!("Search in Vyasa 0.5 answers in 12 ms. {ADDRESS}"),
        linkedin: format!("{}\n\n{ADDRESS}", words(60)),
        newsletter: Newsletter {
            subject: "Search is faster".to_owned(),
            preview: "The editor now shows results while you are typing".to_owned(),
            summary: words(50),
        },
        card: Card {
            title: "Search is faster".to_owned(),
            label: "Vyasa 0.5".to_owned(),
        },
    }
}

fn set(part: Part, text: &str) -> Drafts {
    let mut drafts = drafts();
    let field = match part {
        Part::X => &mut drafts.x,
        Part::LinkedIn => &mut drafts.linkedin,
        Part::Subject => &mut drafts.newsletter.subject,
        Part::Preview => &mut drafts.newsletter.preview,
        Part::Summary => &mut drafts.newsletter.summary,
        Part::CardTitle => &mut drafts.card.title,
        Part::CardLabel => &mut drafts.card.label,
    };
    text.clone_into(field);
    drafts
}

/// The rules `text` breaks as `part`, in a set that is right otherwise.
fn broken(part: Part, text: &str) -> Vec<Rule> {
    let problems = check(source(), &set(part, text));
    assert!(problems.iter().all(|p| p.part == part), "{problems:?}");
    problems.into_iter().map(|p| p.rule).collect()
}

/// The rules the X text breaks when it says `text` and links to the post.
fn in_x(text: &str) -> Vec<Rule> {
    broken(Part::X, &format!("{text} {ADDRESS}"))
}

fn fact(word: &str) -> Vec<Rule> {
    vec![Rule::UnknownFact(word.to_owned())]
}

#[test]
fn a_right_set_has_no_problem() {
    assert_eq!(check(source(), &drafts()), []);
}

/// A part, a maker of a text of a given length, and the part's lowest and highest length.
type Bound<'a> = (Part, &'a dyn Fn(usize) -> String, usize, usize);

#[test]
fn a_text_over_its_bound_is_refused() {
    // The address counts 23 and the space before it 1.
    let x = |n: usize| format!("{} {ADDRESS}", "a".repeat(n - 24));
    let linked = |n: usize| format!("{} {ADDRESS}", words(n));
    let chars = |n: usize| "a".repeat(n);
    let cases: [Bound; 7] = [
        (Part::X, &x, 25, 280),
        (Part::LinkedIn, &linked, 50, 200),
        (Part::Subject, &chars, 1, 60),
        (Part::Preview, &chars, 40, 110),
        (Part::Summary, &words, 40, 120),
        (Part::CardTitle, &chars, 1, 60),
        (Part::CardLabel, &chars, 1, 40),
    ];
    for (part, text, low, high) in cases {
        assert_eq!(broken(part, &text(low)), [], "{part} at {low}");
        assert_eq!(broken(part, &text(high)), [], "{part} at {high}");
        let mut outside = vec![high + 1];
        if part != Part::X {
            outside.push(low - 1);
        }
        for n in outside {
            let rules = broken(part, &text(n));
            assert!(
                matches!(rules.as_slice(), [Rule::Length { found, .. }] if *found == n),
                "{part} at {n}: {rules:?}"
            );
        }
    }
}

#[test]
fn x_counts_a_link_as_23_and_an_emoji_as_2() {
    for (text, length) in [
        ("", 0),
        ("  abc ", 3),
        ("caf\u{e9}", 4),
        ("cafe\u{301}", 4),
        ("\u{201c}a\u{201d} \u{2014} b\u{2026}", 9),
        ("\u{6f22}\u{5b57}", 4),
        (ADDRESS, 23),
        ("see http://a.b/c, now", 32),
        ("\u{1f680}", 2),
        // A heart and a copyright sign drawn as emoji.
        ("\u{2764}\u{fe0f}", 2),
        ("\u{a9}\u{fe0f}", 2),
        ("\u{a9}", 1),
        // A thumb with a skin tone, a family, a flag, two flags, a keycap.
        ("\u{1f44d}\u{1f3fd}", 2),
        ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 2),
        ("\u{1f1ee}\u{1f1f3}", 2),
        ("\u{1f1ee}\u{1f1f3}\u{1f1f5}\u{1f1f9}", 4),
        ("1\u{fe0f}\u{20e3}", 2),
    ] {
        assert_eq!(x_length(text), length, "{text}");
    }
}

#[test]
fn markup_tags_and_hidden_characters_are_refused() {
    for text in [
        "**Fast** search",
        "__fast__ search",
        "# Fast search",
        "`search` it",
        "[fast](x)",
        "a <b>fast</b> search",
        "a </b> search",
    ] {
        assert_eq!(in_x(text), [Rule::Markup], "{text}");
    }
    for (text, tag) in [
        ("fast #search", "#search"),
        ("(#search)", "#search"),
        ("by @ada", "@ada"),
    ] {
        assert_eq!(in_x(text), [Rule::Tag(tag.to_owned())], "{text}");
    }
    assert_eq!(tag("a #3d view").as_deref(), Some("#3d"));
    assert_eq!(tag("C# is #1"), None);
    for text in ["fast\tsearch", "fast\u{202e}search", "a\u{e0041}b"] {
        assert_eq!(in_x(text), [Rule::Characters], "{text}");
    }
    assert_eq!(in_x("a < b, 1 of 12 and\na line"), fact("1"));
    assert_eq!(in_x("search is < 12 ms\na line"), []);
    assert_eq!(broken(Part::Subject, "one\ntwo"), [Rule::Characters]);
}

#[test]
fn another_link_is_refused() {
    let other = |link: &str| vec![Rule::OtherLink(link.to_owned())];
    for link in ["https://evil.example/x", "ftp://a.b", "evil.example"] {
        assert_eq!(in_x(&format!("go to {link}, now")), other(link), "{link}");
    }
    // A name of the post that looks like one is not.
    assert_eq!(in_x("runs on Node.js"), []);
    let longer = format!("search {ADDRESS}-2");
    assert_eq!(
        broken(Part::X, &longer),
        [
            Rule::OtherLink(format!("{ADDRESS}-2")),
            Rule::Address {
                found: 0,
                allowed: 1..=1
            }
        ]
    );
}

#[test]
fn the_address_stands_where_it_must() {
    let times = |found, allowed| vec![Rule::Address { found, allowed }];
    assert_eq!(broken(Part::X, "search is fast"), times(0, 1..=1));
    assert_eq!(in_x(&format!("see {ADDRESS} and")), times(2, 1..=1));
    assert_eq!(broken(Part::X, &format!("search ({ADDRESS}/).")), []);
    let linked = format!("{} {ADDRESS}", words(40));
    assert_eq!(broken(Part::Summary, &linked), []);
    let twice = format!("{linked} {ADDRESS}");
    assert_eq!(broken(Part::Summary, &twice), times(2, 0..=1));
    assert_eq!(broken(Part::Subject, ADDRESS), times(1, 0..=0));
}

#[test]
fn a_number_not_in_the_post_is_refused() {
    assert_eq!(in_x("search 1000 posts in 12 ms"), []);
    assert_eq!(in_x("search 1,000 posts in 13 ms"), fact("13"));
    assert_eq!(in_x("search a million posts"), fact("million"));
    assert_eq!(in_x("two or three posts"), []);
    // The number that counts a line is none, any other is.
    assert_eq!(in_x("1. fast\n2) small\n3\u{fe0f}\u{20e3} plain\n"), []);
    assert_eq!(in_x("3 times as fast"), fact("3"));
}

#[test]
fn a_name_not_in_the_post_is_refused() {
    assert_eq!(in_x("we asked Ada Smith"), []);
    assert_eq!(in_x("we asked Grace"), fact("Grace"));
    // From the request, and from the site's own words.
    assert_eq!(in_x("see you in Lisbon, says Setu"), []);
    // A word of the post in another case, with a plural or a possessive.
    assert_eq!(in_x("the Editor, the Editors and Vyasa\u{2019}s Post"), []);
    // A new line starts a sentence.
    assert_eq!(in_x("fast search\nHere it is"), []);
}

#[test]
fn a_preview_that_repeats_the_subject_is_refused() {
    let mut drafts = drafts();
    drafts.newsletter.subject = "Search is faster, and the editor shows it".to_owned();
    drafts.newsletter.preview = "search is faster \u{2013} and the editor shows it!".to_owned();
    assert_eq!(
        check(source(), &drafts),
        [Problem {
            part: Part::Preview,
            rule: Rule::RepeatsSubject
        }]
    );
}

#[test]
fn a_card_has_only_characters_it_can_show() {
    assert_eq!(
        broken(Part::CardTitle, "\u{201c}Fast\u{201d} \u{2014} 12\u{a0}ms").len(),
        1
    );
    assert_eq!(
        broken(Part::CardTitle, "\u{201c}Fast\u{201d} \u{2014} 12 ms"),
        []
    );
    assert_eq!(
        broken(Part::CardLabel, "fast \u{1f680}"),
        [Rule::CardCharacter('\u{1f680}')]
    );
}

#[test]
fn a_set_with_another_field_is_not_read() {
    let mut json = serde_json::to_value(drafts()).unwrap();
    assert!(serde_json::from_value::<Drafts>(json.clone()).is_ok());
    json["publish"] = true.into();
    assert!(serde_json::from_value::<Drafts>(json).is_err());
}

#[test]
fn a_message_names_the_part_and_the_rule() {
    let problems = check(source(), &set(Part::Subject, &"a".repeat(61)));
    let messages: Vec<String> = problems.iter().map(ToString::to_string).collect();
    assert_eq!(
        messages,
        ["the newsletter subject has 61 characters, it needs 1 to 60"]
    );
}
