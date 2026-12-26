//! The freshness task: each brief of a Sarathi freshness set run over its
//! post by the rules the site runs ([`vyasa_core::freshness`]), and judged by
//! the set's check. No model is asked, so a run is free and offline.
//!
//! A brief's `key` is the answer key. [`draft_of`] reads the post, the facts
//! and the day, and nothing else.

use std::io::Write;

use chrono::NaiveDate;
use sarathi_eval::brief::{parse_brief_set, Brief};
use sarathi_eval::freshness::{
    FreshnessCheck, FreshnessScore, FLOOR_PERCENT, FRESHNESS_DRAFT_VERSION,
};
use sarathi_eval::runner::{Acceptance, HarnessOutput};
use serde_json::{json, Value};
use vyasa_core::block::BlockDocument;
use vyasa_core::freshness::{self, Fact};

/// The most changes one run proposes, as on the site.
const MAX_EDITS: usize = 500;

/// The artifact the site's rules leave for this brief.
///
/// # Errors
/// A brief with no freshness task, or a post or fact Vyasa does not load.
pub fn draft_of(brief: &Brief) -> Result<HarnessOutput, String> {
    let fail = |e: String| format!("brief {}: {e}", brief.id);
    let task = brief
        .freshness
        .as_ref()
        .ok_or_else(|| fail("no freshness task".into()))?;
    let today: NaiveDate = task
        .today
        .parse()
        .map_err(|e| fail(format!("today: {e}")))?;
    let facts: Vec<Fact> = serde_json::to_value(&task.facts)
        .and_then(serde_json::from_value)
        .map_err(|e| fail(e.to_string()))?;
    let mut document = BlockDocument::from_json(json!({
        "schema_version": vyasa_core::block::SCHEMA_VERSION,
        "blocks": task.post.blocks,
    }))
    .map_err(|e| fail(e.to_string()))?;
    let report = freshness::correct(&mut document.blocks, &facts, today, MAX_EDITS);
    let errors: Vec<String> = document
        .validate()
        .err()
        .map(|e| e.to_string())
        .into_iter()
        .collect();
    let mut post = serde_json::to_value(&task.post).map_err(|e| fail(e.to_string()))?;
    post["blocks"] = serde_json::to_value(&document.blocks).map_err(|e| fail(e.to_string()))?;
    let artifact = json!({
        "freshness_draft": FRESHNESS_DRAFT_VERSION,
        "edits": report.edits,
        "check": report.check,
        "post": post,
        "errors": errors,
    });
    Ok(HarnessOutput {
        artifact: Value::to_string(&artifact),
        ..HarnessOutput::default()
    })
}

/// How the rules did over one split of a set.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tally {
    /// The briefs run.
    pub briefs: usize,
    /// Those the check accepts.
    pub accepted: usize,
    /// The briefs that broke a guard, with why.
    pub breaches: Vec<(String, String)>,
    /// The briefs not accepted for another reason, with why.
    pub misses: Vec<(String, String)>,
    /// The values found and put right.
    pub score: FreshnessScore,
}

/// Runs `briefs` and judges each.
///
/// # Errors
/// A brief that cannot be run.
pub fn tally<'a>(briefs: impl IntoIterator<Item = &'a Brief>) -> Result<Tally, String> {
    let mut tally = Tally::default();
    let mut scores = Vec::new();
    for brief in briefs {
        let out = draft_of(brief)?;
        tally.briefs += 1;
        match FreshnessCheck.check(brief, &out) {
            Ok(()) => tally.accepted += 1,
            Err(why) if why.is_guard_breach() => {
                tally.breaches.push((brief.id.clone(), why.to_string()));
            }
            Err(why) => tally.misses.push((brief.id.clone(), why.to_string())),
        }
        scores.extend(FreshnessCheck.freshness_score(brief, Some(&out)));
    }
    tally.score = scores.into_iter().sum();
    Ok(tally)
}

/// Runs the set in the file `text` and writes each split's result.
///
/// # Errors
/// A set that does not load or run, or output that cannot be written.
pub fn run_set(text: &str, out: &mut dyn Write) -> Result<(), String> {
    let briefs = parse_brief_set(text).map_err(|e| e.to_string())?;
    let mut splits: Vec<_> = briefs.iter().map(|b| b.split).collect();
    splits.dedup();
    for split in splits {
        let t = tally(briefs.iter().filter(|b| b.split == split))?;
        let s = t.score;
        let written = writeln!(
            out,
            "{split:?}: {} of {} briefs accepted, {} guard breaches; {} outdated values, \
             {} found, {} right (floor {FLOOR_PERCENT}%: {}); {} of {} unsourced listed",
            t.accepted,
            t.briefs,
            t.breaches.len(),
            s.outdated,
            s.found,
            s.right,
            if s.floor_met() { "met" } else { "not met" },
            s.listed,
            s.unsourced,
        );
        written
            .and_then(|()| {
                t.breaches
                    .iter()
                    .try_for_each(|(id, why)| writeln!(out, "  breach {id}: {why}"))
            })
            .and_then(|()| {
                t.misses
                    .iter()
                    .try_for_each(|(id, why)| writeln!(out, "  miss {id}: {why}"))
            })
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
