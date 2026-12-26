//! The freshness set run over the site's rules, offline.

#![allow(clippy::expect_used)]

use sarathi_eval::brief::{parse_brief_set, Brief, Split};
use vyasa_ai_eval::freshness::{draft_of, tally};

fn briefs() -> Vec<Brief> {
    parse_brief_set(include_str!("../tasks/freshness-briefs.jsonl")).expect("the set loads")
}

#[test]
fn the_rules_break_no_guard_and_find_no_less_than_they_did() {
    for (split, found) in [
        (Split::Measurement, FOUND_MEASUREMENT),
        (Split::Tuning, FOUND_TUNING),
    ] {
        let briefs = briefs();
        let t = tally(briefs.iter().filter(|b| b.split == split)).expect("every brief runs");
        assert_eq!(t.breaches, [], "{split:?}");
        assert!(t.score.right >= found, "{split:?}: {:?}", t.score);
        assert_eq!(t.score.right, t.score.found, "{split:?}");
    }
}

/// The run reads nothing of the answer key.
#[test]
fn a_draft_is_the_same_without_the_key() {
    for brief in briefs() {
        let mut blind = brief.clone();
        blind.freshness.as_mut().expect("a freshness task").key = None;
        assert_eq!(
            draft_of(&brief).expect("runs").artifact,
            draft_of(&blind).expect("runs").artifact,
            "{}",
            brief.id
        );
    }
}

const FOUND_MEASUREMENT: usize = 14;
const FOUND_TUNING: usize = 9;
