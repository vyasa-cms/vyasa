use chrono::NaiveDate;
use serde_json::json;

use super::{find, Fact, FactKind, Report};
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
