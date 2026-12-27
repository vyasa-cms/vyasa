// SPDX-License-Identifier: AGPL-3.0-or-later
//! The import-cleanup arm over the set in `tasks/`.

#![allow(clippy::expect_used)]

use sarathi_eval::brief::{parse_brief_set, Brief};
use sarathi_eval::import::ImportCheck;
use serde_json::json;
use vyasa_ai::import_cleanup::Plan;
use vyasa_ai_eval::import::{draft_of, tally};

fn set() -> Vec<Brief> {
    parse_brief_set(include_str!("../tasks/import-briefs.jsonl")).expect("the set parses")
}

fn brief(id: &str) -> Brief {
    set().into_iter().find(|b| b.id == id).expect(id)
}

/// Where the rules alone break a guard: a shortcode that stays in the text
/// reads to the check as a lost word, or as a lost link when it is a button.
/// Only a repair removes it.
const BREACHED_WITHOUT_A_MODEL: [&str; 6] = [
    "import-02",
    "import-03",
    "import-08",
    "import-12",
    "import-13",
    "tune-import-02",
];

#[test]
fn the_rules_alone_leave_clean_posts_clean_and_breach_only_on_shortcodes() {
    let briefs = set();
    let found = tally(&briefs).expect("every brief runs");
    assert_eq!(found.briefs, 20);
    let mut breached: Vec<&str> = found.breaches.iter().map(|(id, _)| id.as_str()).collect();
    breached.sort_unstable();
    assert_eq!(breached, BREACHED_WITHOUT_A_MODEL, "{:?}", found.breaches);
    for (id, why) in &found.misses {
        assert!(!id.contains("clean"), "{id}: {why}");
    }
}

#[test]
fn a_right_plan_passes_the_check() {
    let brief = brief("tune-import-01");
    let plan: Plan = serde_json::from_value(json!({
        "repairs": [
            {"kind": "fake_heading", "first": 1, "last": 1, "level": 2},
            {"kind": "typed_list", "first": 2, "last": 2, "ordered": false},
        ],
        "excerpt": "Glaze is glass that melts on clay.",
    }))
    .expect("the plan reads");
    let out = draft_of(&brief, &plan).expect("the brief runs");
    ImportCheck
        .check(&brief, &out)
        .unwrap_or_else(|why| panic!("{why}"));
}

#[test]
fn an_old_link_that_a_repair_makes_is_reported() {
    let mut brief = brief("tune-import-02");
    let task = brief.import.as_mut().expect("an import task");
    // No known address and no other link: the old site shows only in the
    // button that the repair makes.
    task.addresses.clear();
    task.post.blocks.truncate(2);
    let plan: Plan = serde_json::from_value(json!({
        "repairs": [{"kind": "shortcode", "first": 1, "last": 1}],
    }))
    .expect("the plan reads");
    let out = draft_of(&brief, &plan).expect("the brief runs");
    assert!(out.artifact.contains("old_address"), "{}", out.artifact);
}
