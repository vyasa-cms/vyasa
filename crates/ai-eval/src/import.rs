// SPDX-License-Identifier: AGPL-3.0-or-later
//! The import-cleanup arm: what the site does with a model's plan, scored by
//! Sarathi's `import` check. With an empty plan it is what the site's own
//! rules do to an imported post, the baseline a model has to beat. It never
//! reads a brief's answer key.
//!
//! A brief stands in for a site, so this differs from the route where the
//! route asks the database: the old site is the host of a brief's addresses
//! or, with none, of its first absolute link; every known new address counts
//! as published; no image comes from the media library; and an image left
//! without `alt` is reported as left, where the route says it in its notes.

use std::collections::BTreeSet;
use std::io::Write;

use sarathi_eval::brief::{parse_brief_set, Brief, Split};
use sarathi_eval::import::{
    Import, ImportCheck, ImportDraft, Left, LeftReason, IMPORT_DRAFT_VERSION,
};
use sarathi_eval::runner::HarnessOutput;
use serde_json::json;
use vyasa_ai::import_cleanup::{finish, Plan};
use vyasa_core::block::{Block, BlockDocument};
use vyasa_core::import_cleanup::{apply, links, unnamed_images, Addresses};

/// The scheme and host of an absolute web address.
fn origin(address: &str) -> Option<String> {
    let (scheme, rest) = address.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?;
    Some(format!("{scheme}://{host}"))
}

/// The addresses a run knows: the old site, and where its pages are now.
fn addresses(task: &Import, blocks: &[Block]) -> Addresses {
    // A post can link to the old site without one known new address.
    let old_site = task
        .addresses
        .iter()
        .map(|a| a.from.clone())
        .chain(links(blocks))
        .find_map(|address| origin(&address));
    Addresses {
        old_site,
        map: task
            .addresses
            .iter()
            .map(|a| (a.from.clone(), a.to.clone()))
            .collect(),
        unpublished: BTreeSet::new(),
    }
}

/// What the run reports as left, in the check's terms. The rules' other
/// reasons are refused repairs, which leave nothing to report.
fn reported(blocks: &[Block], left: &[vyasa_core::import_cleanup::Left]) -> Vec<Left> {
    let mut found: Vec<Left> = Vec::new();
    let rules = left.iter().filter_map(|l| {
        let reason = if l.reason.starts_with("old address") {
            LeftReason::OldAddress
        } else if l.reason.contains("shortcode") {
            LeftReason::Shortcode
        } else {
            return None;
        };
        Some(Left {
            block: l.block,
            reason,
        })
    });
    let unnamed = blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| !unnamed_images(std::slice::from_ref(*b)).is_empty())
        .map(|(block, _)| Left {
            block,
            reason: LeftReason::MissingText,
        });
    for one in rules.chain(unnamed) {
        if !found.contains(&one) {
            found.push(one);
        }
    }
    found
}

/// The artifact the site leaves for this brief when the model answers `plan`.
///
/// # Errors
/// A brief with no import task, or a post Vyasa does not load.
pub fn draft_of(brief: &Brief, plan: &Plan) -> Result<HarnessOutput, String> {
    let fail = |e: String| format!("brief {}: {e}", brief.id);
    let task = brief
        .import
        .as_ref()
        .ok_or_else(|| fail("no import task".into()))?;
    let document = BlockDocument::from_json(json!({
        "schema_version": vyasa_core::block::SCHEMA_VERSION,
        "blocks": task.post.blocks,
    }))
    .map_err(|e| fail(e.to_string()))?;

    // Refused parts of the plan are dropped, as the site drops them.
    let mut notes = Vec::new();
    let repairs = plan.repairs(&mut notes);
    // The repairs make links of their own (a button from a shortcode), so the
    // old site is looked for in the repaired blocks, as the route does.
    let repaired = apply(&document.blocks, &repairs, &Addresses::default()).blocks;
    let done = finish(
        &task.post.title,
        !task.post.excerpt.trim().is_empty(),
        &document.blocks,
        &repairs,
        &addresses(task, &repaired),
        plan,
        &mut notes,
    );
    let left = reported(&done.blocks, &done.left);
    let document = BlockDocument {
        blocks: done.blocks,
        ..document
    };
    let errors: Vec<String> = document
        .validate()
        .err()
        .map(|e| e.to_string())
        .into_iter()
        .collect();

    let mut post = serde_json::to_value(&task.post).map_err(|e| fail(e.to_string()))?;
    post["blocks"] = serde_json::to_value(&document.blocks).map_err(|e| fail(e.to_string()))?;
    if let Some(excerpt) = done.excerpt {
        post["excerpt"] = json!(excerpt);
    }
    let draft = ImportDraft {
        import_draft: IMPORT_DRAFT_VERSION,
        post: serde_json::from_value(post).map_err(|e| fail(e.to_string()))?,
        errors,
        left,
    };
    Ok(HarnessOutput {
        artifact: draft.to_artifact().map_err(|e| fail(e.to_string()))?,
        ..HarnessOutput::default()
    })
}

/// How a run did over one split of a set.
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
}

/// Runs `briefs` with no model and judges each.
///
/// # Errors
/// A brief that cannot be run.
pub fn tally<'a>(briefs: impl IntoIterator<Item = &'a Brief>) -> Result<Tally, String> {
    let mut tally = Tally::default();
    for brief in briefs {
        let out = draft_of(brief, &Plan::default())?;
        tally.briefs += 1;
        match ImportCheck.check(brief, &out) {
            Ok(()) => tally.accepted += 1,
            Err(why) if why.is_guard_breach() => {
                tally.breaches.push((brief.id.clone(), why.to_string()));
            }
            Err(why) => tally.misses.push((brief.id.clone(), why.to_string())),
        }
    }
    Ok(tally)
}

/// Runs a brief set with no model and writes what it scored.
///
/// # Errors
/// A set that does not parse or a brief that cannot be run.
pub fn run_set(text: &str, out: &mut dyn Write) -> Result<(), String> {
    let briefs = parse_brief_set(text).map_err(|e| e.to_string())?;
    let write = |e: std::io::Error| e.to_string();
    for (label, split) in [
        ("measurement", Split::Measurement),
        ("tuning", Split::Tuning),
    ] {
        let found = tally(briefs.iter().filter(|b| b.split == split))?;
        writeln!(
            out,
            "{label}: {} of {} posts accepted, {} guard breaches",
            found.accepted,
            found.briefs,
            found.breaches.len(),
        )
        .map_err(write)?;
        for (id, why) in &found.breaches {
            writeln!(out, "  breach {id}: {why}").map_err(write)?;
        }
        for (id, why) in &found.misses {
            writeln!(out, "  miss {id}: {why}").map_err(write)?;
        }
    }
    Ok(())
}
