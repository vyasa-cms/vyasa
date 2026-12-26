use chrono::NaiveDate;
use serde_json::json;

use super::{correct, find, Fact, FactKind, Report};
use crate::block::types::{Block, BlockKind};

fn day(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("a real day")
}

fn fact(id: &str, kind: FactKind, subject: &str, current: &str) -> Fact {
    Fact {
        id: id.into(),
        kind,
        subject: subject.into(),
        current: current.into(),
        former: None,
        source: "https://example.org/releases".into(),
        checked: day(2026, 12, 1),
        from: None,
    }
}

fn rename(id: &str, former: &str, current: &str) -> Fact {
    Fact {
        former: Some(former.into()),
        ..fact(id, FactKind::Rename, former, current)
    }
}

fn para(text: &str) -> Block {
    Block::new(BlockKind::Paragraph, json!({ "text": text }))
}

fn run(blocks: &[Block], facts: &[Fact]) -> Report {
    find(blocks, facts, day(2026, 12, 23))
}

fn edits(report: &Report) -> Vec<(&str, &str, &str)> {
    report
        .edits
        .iter()
        .map(|e| (e.find.as_str(), e.replace.as_str(), e.fact.as_str()))
        .collect()
}

fn listed(report: &Report) -> Vec<&str> {
    report.check.iter().map(|c| c.words.as_str()).collect()
}

#[test]
fn an_old_version_and_price_get_an_edit_that_keeps_their_form() {
    let facts = [
        fact("app", FactKind::Version, "Lumen app", "2.6"),
        fact("day", FactKind::Price, "day ticket", "€6.50"),
    ];
    let report = run(
        &[
            para("Install Lumen app v2.4 first."),
            para("A day ticket costs €5."),
        ],
        &facts,
    );
    assert_eq!(
        edits(&report),
        [("v2.4", "v2.6", "app"), ("€5", "€6.50", "day")]
    );
    assert_eq!(report.edits[1].block, [1]);
    assert!(report.check.is_empty());
}

#[test]
fn a_current_post_is_left_alone() {
    let facts = [
        fact("app", FactKind::Version, "Lumen", "2.6"),
        fact("open", FactKind::Date, "pool opens", "1 May 2027"),
    ];
    let report = run(
        &[
            para("Lumen 2.6 is out."),
            para("The pool opens on May 1, 2027."),
        ],
        &facts,
    );
    assert_eq!(report, Report::default());
}

#[test]
fn history_quotations_and_changelogs_are_left_alone() {
    let facts = [fact("app", FactKind::Version, "Lumen", "2.6")];
    let mut quote = Block::new(BlockKind::Quote, json!({}));
    quote.children = vec![para("Lumen 2.1 is all we need.")];
    let blocks = [
        para("Lumen 2.2 added dark mode."),
        quote,
        Block::new(BlockKind::Heading, json!({"level": 2, "text": "Changelog"})),
        para("Lumen 2.3: fixes."),
        Block::new(BlockKind::Heading, json!({"level": 2, "text": "Setup"})),
        para("Use Lumen 2.4."),
    ];
    let report = run(&blocks, &facts);
    assert_eq!(edits(&report), [("2.4", "2.6", "app")]);
    assert_eq!(report.edits[0].block, [5]);
}

#[test]
fn a_measure_is_not_a_version() {
    let facts = [fact("app", FactKind::Version, "Lumen", "2.6")];
    let report = run(&[para("The Lumen tour is 2.4 km long, 80% flat.")], &facts);
    assert_eq!(report, Report::default());
}

#[test]
fn the_closer_of_two_names_wins() {
    let facts = [
        fact("app", FactKind::Version, "Lumen", "2.6"),
        fact("plugin", FactKind::Version, "Lumen sync plugin", "1.9"),
    ];
    let report = run(&[para("Get the Lumen sync plugin 1.4.")], &facts);
    assert_eq!(edits(&report), [("1.4", "1.9", "plugin")]);
}

#[test]
fn a_later_value_waits_for_its_day() {
    let mut next = fact("next", FactKind::Price, "day ticket", "€8");
    next.from = Some(day(2027, 1, 1));
    let now = fact("day", FactKind::Price, "day ticket", "€6");
    let report = run(&[para("A day ticket costs €6.")], &[now, next]);
    assert_eq!(report, Report::default());
}

#[test]
fn what_no_entry_covers_is_listed_without_an_edit() {
    let report = run(&[para("Locks cost 4 euros and need version 3.1.")], &[]);
    assert!(report.edits.is_empty());
    assert_eq!(listed(&report), ["4 euros", "3.1"]);
}

#[test]
fn two_values_beside_one_subject_are_listed_and_not_guessed() {
    let facts = [fact("day", FactKind::Price, "day ticket", "€6")];
    let report = run(&[para("A day ticket is €5 and a locker €2.")], &facts);
    assert!(report.edits.is_empty());
    assert_eq!(listed(&report), ["€5", "€2"]);
}

#[test]
fn a_rename_is_made_in_text_and_code_but_not_in_history_or_addresses() {
    let facts = [rename("cli", "lumctl", "lumen")];
    let blocks = [
        para("Run lumctl to start. It was called lumctl in 2024."),
        Block::new(BlockKind::Code, json!({"code": "lumctl serve"})),
        para("See <a href=\"https://example.org/lumctl\">the guide</a>."),
    ];
    let report = run(&blocks, &facts);
    assert_eq!(
        edits(&report),
        [
            ("Run lumctl", "Run lumen", "cli"),
            ("lumctl", "lumen", "cli")
        ]
    );
}

#[test]
fn a_table_cell_reads_its_row_and_column() {
    let facts = [fact("eve", FactKind::Price, "evening ticket", "€4")];
    let table = Block::new(
        BlockKind::Table,
        json!({"header": ["Ticket", "Price"], "rows": [["Evening", "€3"], ["Day", "€6"]]}),
    );
    let report = run(&[table], &facts);
    assert_eq!(edits(&report), [("€3", "€4", "eve")]);
    assert_eq!(listed(&report), ["€6"]);
}

#[test]
fn every_find_occurs_once_in_its_text() {
    let facts = [fact("app", FactKind::Version, "Lumen", "2.6")];
    let text = "Lumen 2.6 is new. Old guides say Lumen 2.4. Then Lumen added 2.4 support.";
    let report = run(&[para(text)], &facts);
    assert_eq!(report.edits.len(), 1);
    assert_eq!(text.matches(report.edits[0].find.as_str()).count(), 1);
}

#[test]
fn an_unknown_field_of_an_entry_is_refused() {
    let entry = json!({"id": "a", "kind": "version", "subject": "x", "current": "1.0",
        "source": "s", "checked": "2026-12-01", "until": "2027-01-01"});
    assert!(serde_json::from_value::<Fact>(entry).is_err());
}

#[test]
fn only_the_subject_right_before_a_value_is_edited() {
    let facts = [
        fact("app", FactKind::Version, "Lumen", "2.6"),
        fact("plugin", FactKind::Version, "Lumen sync plugin", "1.9"),
        fact("day", FactKind::Price, "day ticket", "€6"),
    ];
    for text in [
        "Lumen needs Postgres 14.2.",
        "Lumen is 3.5 times faster.",
        "The Lumen sync plugin works with Lumen 2.6.",
        "A day ticket saves you 24 euros a year.",
        "With a day ticket, parking is €3.",
        "Lumen 3.0 will add sync.",
        "Lumen 2.6.1 is out.",
        "A day ticket costs $5.",
        "The sign said “Lumen 2.4”.",
        "Run <code>pip install lumen==2.4</code> now.",
        "A day ticket costs €5 less.",
    ] {
        let report = run(&[para(text)], &facts);
        assert!(report.edits.is_empty(), "{text}: {:?}", report.edits);
    }
}

#[test]
fn a_value_not_yet_in_force_is_left_and_later_replaces() {
    let mut next = fact("next", FactKind::Price, "day ticket", "€8");
    next.from = Some(day(2027, 1, 1));
    let facts = [fact("day", FactKind::Price, "day ticket", "€6"), next];
    let soon = [para("From January a day ticket costs €8.")];
    assert_eq!(run(&soon, &facts), Report::default());
    let then = find(&[para("A day ticket costs €6.")], &facts, day(2027, 2, 1));
    assert_eq!(edits(&then), [("€6", "€8", "next")]);
}

#[test]
fn places_that_run_into_each_other_become_one_edit() {
    let facts = [rename("cli", "lumctl", "lumen")];
    let report = run(&[para("Run lumctl. Run lumctl.")], &facts);
    assert_eq!(
        edits(&report),
        [("Run lumctl. Run lumctl", "Run lumen. Run lumen", "cli")]
    );
}

#[test]
fn a_very_repetitive_text_ends_quickly_and_lists_the_rest() {
    let facts = [rename("cli", "lumctl", "lumen")];
    let started = std::time::Instant::now();
    let report = run(&[para(&"lumctl ".repeat(400))], &facts);
    assert!(started.elapsed().as_secs() < 5);
    assert_eq!(report.check.len(), 400);
}

#[test]
fn addresses_and_longer_names_keep_the_old_name() {
    let facts = [rename("cli", "lumctl", "lumen")];
    let text = "See https://example.org/lumctl/docs, lumctl-sync and me@lumctl.org.";
    assert_eq!(run(&[para(text)], &facts), Report::default());
}

#[test]
fn a_table_find_is_alone_in_the_whole_table() {
    let facts = [fact("eve", FactKind::Price, "evening ticket", "€4")];
    let table = Block::new(
        BlockKind::Table,
        json!({"header": ["Ticket", "Price"], "rows": [["Evening", "€3"], ["Child", "€3"]]}),
    );
    let report = run(&[table], &facts);
    assert!(report.edits.is_empty());
    assert_eq!(listed(&report), ["€3", "€3"]);
}

#[test]
fn a_column_of_another_product_is_not_edited() {
    let facts = [fact("app", FactKind::Version, "Lumen", "2.6")];
    let table = Block::new(
        BlockKind::Table,
        json!({"header": ["Lumen", "Postgres"], "rows": [["2.6", "1.2"]]}),
    );
    assert!(run(&[table], &facts).edits.is_empty());
}

#[test]
fn a_date_edit_writes_only_the_date() {
    let facts = [fact(
        "open",
        FactKind::Date,
        "pool opens",
        "1 May 2027 at noon",
    )];
    let report = run(&[para("The pool opens on 2026-05-01.")], &facts);
    assert_eq!(edits(&report), [("2026-05-01", "1 May 2027", "open")]);
}

#[test]
fn text_outside_ascii_and_unclosed_marks_are_read() {
    let facts = [fact("day", FactKind::Price, "day ticket", "€6")];
    let report = run(&[para("Ünïcode — a day ticket €5 <b and “open")], &facts);
    assert_eq!(edits(&report), [("€5", "€6", "day")]);
}

#[test]
fn a_history_heading_in_a_box_ends_with_it() {
    let facts = [fact("app", FactKind::Version, "Lumen", "2.6")];
    let mut list = Block::new(BlockKind::List, json!({}));
    list.children = vec![Block::new(
        BlockKind::Heading,
        json!({"level": 3, "text": "Changelog"}),
    )];
    let blocks = [
        Block::new(
            BlockKind::Heading,
            json!({"level": 2, "text": "A short history of the pool"}),
        ),
        list,
        para("Use Lumen 2.4."),
    ];
    assert_eq!(edits(&run(&blocks, &facts)), [("2.4", "2.6", "app")]);
}

#[test]
fn values_and_names_that_overlap_are_read_without_a_crash() {
    let day_ticket = [fact("day", FactKind::Price, "day ticket", "€6")];
    for text in ["Price 10€20.", "1 may 0005, 2026"] {
        run(&[para(text)], &day_ticket);
    }
    // Two entries under one id, whose names share a word.
    let shared = [rename("cli", "lumen go", "x"), rename("cli", "go far", "y")];
    let report = run(&[para("lumen go far")], &shared);
    assert!(report.edits.is_empty());
    assert_eq!(listed(&report), ["lumen go far"]);
    let blank = [rename("cli", " ", "x")];
    assert_eq!(
        run(&[para("<a title=\"é\">x</a> y")], &blank),
        Report::default()
    );
}

#[test]
fn a_sentence_of_many_values_ends_quickly() {
    let facts = [fact("app", FactKind::Version, "Lumen", "2.6")];
    let started = std::time::Instant::now();
    let report = run(&[para(&"v1.0 ".repeat(40_000))], &facts);
    assert!(started.elapsed().as_secs() < 30);
    assert_eq!(report.check.len(), 40_000);
}

#[test]
fn a_rename_reads_inline_tags_as_no_part_of_the_name() {
    let spaced = [rename("cli", " x", "z")];
    assert_eq!(run(&[para("<br>x is fine")], &spaced), Report::default());
    let facts = [rename("cli", "lumctl", "lumen")];
    let report = run(&[para("Run <b>lumctl</b> now.")], &facts);
    assert_eq!(edits(&report), [("lumctl", "lumen", "cli")]);
    let report = run(&[para("Download<br>lumctl today.")], &facts);
    assert_eq!(edits(&report), [("lumctl", "lumen", "cli")]);
    for text in [
        "Run <b>lumctl</b>-server now.",
        "Open <code>lumctl</code>.yaml first.",
        "See https://example.org/<wbr>lumctl today.",
        "Ask my<b>lumctl</b> now.",
    ] {
        assert_eq!(run(&[para(text)], &facts), Report::default(), "{text}");
    }
}

#[test]
fn a_sentence_about_the_renaming_is_left_alone() {
    let facts = [rename("cli", "lumctl", "lumen")];
    for text in [
        "lumctl has been renamed to lumen.",
        "lumctl will be renamed lumen in 2027.",
        "lumctl is now lumen.",
        "Docs live at lumctl.dev today.",
    ] {
        assert_eq!(run(&[para(text)], &facts), Report::default(), "{text}");
    }
    let longer = [rename("cloud", "Lumen Cloud", "Lumen")];
    let report = run(&[para("Sign in to Lumen Cloud.")], &longer);
    assert_eq!(edits(&report), [("Lumen Cloud", "Lumen", "cloud")]);
}

#[test]
fn a_table_edit_that_is_listed_keeps_its_place() {
    let facts = [fact("eve", FactKind::Price, "evening ticket", "€4")];
    let table = Block::new(
        BlockKind::Table,
        json!({"header": ["Ticket", "Price"],
            "rows": [["Evening", "€3"], ["Day", "€6"], ["Child", "€3"]]}),
    );
    let report = run(&[table], &facts);
    assert!(report.edits.is_empty());
    assert_eq!(listed(&report), ["€3", "€6", "€3"]);
}

#[test]
fn a_reports_edits_are_written_into_text_and_table_cells() {
    let facts = [fact("app", FactKind::Version, "Lumen app", "2.6")];
    let table = Block::new(
        BlockKind::Table,
        json!({"header": ["Lumen app"], "rows": [["v2.3"]]}),
    );
    let mut blocks = vec![para("Install Lumen app v2.4 first."), table];
    let report = run(&blocks, &facts);
    assert_eq!(report.edits.len(), 2, "{report:?}");
    assert!(super::apply(&mut blocks, &report.edits).is_empty());
    assert_eq!(blocks[0].attrs["text"], "Install Lumen app v2.6 first.");
    assert_eq!(blocks[1].attrs["rows"][0][0], "v2.6");
    // The words are gone now, so a second writing changes nothing.
    assert_eq!(super::apply(&mut blocks, &report.edits).len(), 2);
}

#[test]
fn a_sheet_is_refused_for_a_repeated_id_a_blank_value_or_a_rename_without_a_former_name() {
    let entry = |id: &str, kind: &str| {
        json!({"id": id, "kind": kind, "subject": "Lumen app", "current": "2.6",
               "source": "https://example.org", "checked": "2026-12-01"})
    };
    let sheet = |value| super::check_sheet(&value);
    assert!(sheet(serde_json::Value::Null).expect("no sheet").is_empty());
    assert_eq!(
        sheet(json!([entry("a", "version")]))
            .expect("a sheet")
            .len(),
        1
    );
    assert!(sheet(json!([entry("a", "version"), entry("a", "price")])).is_err());
    assert!(sheet(json!([entry(" ", "version")])).is_err());
    assert!(sheet(json!([entry("a", "rename")])).is_err());
    assert!(sheet(json!({"not": "a list"})).is_err());
}

#[test]
fn an_edit_keeps_the_markup_and_reaches_a_nested_block() {
    let facts = [rename("cli", "lumctl", "lumen")];
    let mut item = Block::new(BlockKind::Group, json!({}));
    item.children = vec![para(
        "<a href=\"/docs\">Run <strong>lumctl</strong></a> now.",
    )];
    let mut blocks = vec![item];
    let report = run(&blocks, &facts);
    assert!(
        super::apply(&mut blocks, &report.edits).is_empty(),
        "{report:?}"
    );
    assert_eq!(
        blocks[0].children[0].attrs["text"],
        "<a href=\"/docs\">Run <strong>lumen</strong></a> now."
    );
}

#[test]
fn two_values_in_one_block_are_both_written_and_a_repeated_one_is_not() {
    let facts = [
        rename("cli", "lumctl", "lum"),
        rename("web", "Lumen Cloud", "Lumen Web"),
    ];
    let mut blocks = vec![para("Run lumctl, then open Lumen Cloud.")];
    let report = run(&blocks, &facts);
    assert!(super::apply(&mut blocks, &report.edits).is_empty());
    assert_eq!(blocks[0].attrs["text"], "Run lum, then open Lumen Web.");

    let edit = super::Edit {
        block: vec![0],
        find: "lumen".to_owned(),
        replace: "other".to_owned(),
        fact: "cli".to_owned(),
    };
    let mut twice = vec![para("lumen and lumen")];
    assert_eq!(
        super::apply(&mut twice, std::slice::from_ref(&edit)).len(),
        1
    );
    assert_eq!(twice[0].attrs["text"], "lumen and lumen");
}

#[test]
fn a_sheet_is_refused_for_markup_a_long_value_or_too_many_entries() {
    let entry = |id: String, current: String| {
        json!({"id": id, "kind": "version", "subject": "Lumen app", "current": current,
               "source": "https://example.org", "checked": "2026-12-01"})
    };
    let one = |current: String| super::check_sheet(&json!([entry("a".to_owned(), current)]));
    assert!(one("<b>2.6".to_owned()).is_err());
    assert!(one("2 > 1".to_owned()).is_err());
    assert!(one("R&D 2".to_owned()).is_ok());
    assert!(one("x".repeat(500)).is_ok());
    assert!(one("x".repeat(501)).is_err());
    let many = |count: usize| {
        let entries: Vec<_> = (0..count)
            .map(|i| entry(i.to_string(), "1".to_owned()))
            .collect();
        super::check_sheet(&json!(entries))
    };
    assert!(many(500).is_ok());
    assert!(many(501).is_err());
}

#[test]
fn a_sentence_that_says_when_something_began_keeps_the_old_name() {
    let facts = [rename("evening", "Café Lingua", "Talk Table")];
    let report = run(
        &[para(
            "The evening began in 2018 as Café Lingua, in the kitchen.",
        )],
        &facts,
    );
    assert_eq!(report, Report::default());
}

#[test]
fn a_version_is_matched_by_the_name_before_the_description() {
    let facts = [
        fact(
            "server",
            FactKind::Version,
            "Shoebox Photos, the server: newest version",
            "5.3",
        ),
        fact(
            "app",
            FactKind::Version,
            "Shoebox Mobile: newest version",
            "2.1",
        ),
    ];
    let report = run(&[para("This page is for Shoebox Photos 5.1.")], &facts);
    assert_eq!(edits(&report), [("5.1", "5.3", "server")]);
}

#[test]
fn a_price_is_not_matched_by_a_part_of_the_subject() {
    let facts = [fact(
        "child",
        FactKind::Price,
        "Day ticket, child",
        "4 euros",
    )];
    let report = run(&[para("A day ticket costs 6 euros.")], &facts);
    assert_eq!(edits(&report), []);
}

#[test]
fn what_cannot_be_written_or_is_over_the_cap_is_listed() {
    let facts = [fact("day", FactKind::Price, "day ticket", "6 euros")];
    let mut blocks = [
        para("A day ticket costs 5 euros."),
        para("A day ticket costs 4 euros."),
    ];
    let report = correct(&mut blocks, &facts, day(2026, 12, 23), 1);
    assert_eq!(edits(&report), [("5 euros", "6 euros", "day")]);
    assert_eq!(listed(&report), ["4 euros"]);
    assert_eq!(blocks[0].attrs["text"], "A day ticket costs 6 euros.");
    assert_eq!(blocks[1].attrs["text"], "A day ticket costs 4 euros.");
}

#[test]
fn the_oldest_supported_version_is_not_taken_for_the_newest() {
    let facts = [fact(
        "min",
        FactKind::Version,
        "Shoebox Photos, oldest version that gets fixes",
        "5.0",
    )];
    let report = run(&[para("This page is for Shoebox Photos 4.1.")], &facts);
    assert_eq!(edits(&report), []);
}
