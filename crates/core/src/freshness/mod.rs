//! Content freshness by rules: compares one post with the site's facts sheet.
//!
//! An edit is proposed only for a value that the sheet shows to be old, and
//! writes only what the cited entry holds. A version or a price that no entry
//! covers is listed to be checked, without an edit. No model, no network.

mod scan;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::block::types::{Block, BlockKind};

/// What a facts sheet entry is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactKind {
    /// A version number.
    Version,
    /// A price with its currency.
    Price,
    /// A day.
    Date,
    /// Something that has a new name.
    Rename,
}

/// One entry of the facts sheet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fact {
    /// Name of the entry, which an edit cites.
    pub id: String,
    /// What kind of value it holds.
    pub kind: FactKind,
    /// What it is about, in words.
    pub subject: String,
    /// The value today, as it may be written.
    pub current: String,
    /// The old name; only a rename has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub former: Option<String>,
    /// Address or document it was checked against.
    pub source: String,
    /// The day of the check.
    pub checked: NaiveDate,
    /// For a value that starts later: until this day it is not current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<NaiveDate>,
}

/// A proposed change of one place in one block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Edit {
    /// Path of child indexes to the block.
    pub block: Vec<usize>,
    /// Words that occur exactly once in the block's text.
    pub find: String,
    /// The words to put there.
    pub replace: String,
    /// `id` of the entry that shows the value is old.
    pub fact: String,
}

/// A value that may be old and that no entry covers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Path of child indexes to the block.
    pub block: Vec<usize>,
    /// The value as it is written.
    pub words: String,
}

/// What a run found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Proposed changes, in reading order.
    pub edits: Vec<Edit>,
    /// Values to check by hand, in reading order.
    pub check: Vec<Check>,
}

/// Compares `blocks` with `facts` on the day `today`.
///
/// An entry whose `from` is after `today` is not used. With an empty sheet the
/// report can only list values.
#[must_use]
pub fn find(blocks: &[Block], facts: &[Fact], today: NaiveDate) -> Report {
    let facts: Vec<&Fact> = facts
        .iter()
        .filter(|f| f.from.is_none_or(|from| from <= today))
        .collect();
    let mut walk = Walk {
        facts: &facts,
        report: Report::default(),
        path: Vec::new(),
        history_level: None,
    };
    walk.blocks(blocks);
    walk.report
}

struct Walk<'a> {
    facts: &'a [&'a Fact],
    report: Report,
    path: Vec<usize>,
    /// Level of the changelog heading whose section is being read.
    history_level: Option<u64>,
}

impl Walk<'_> {
    fn blocks(&mut self, blocks: &[Block]) {
        for (index, block) in blocks.iter().enumerate() {
            self.path.push(index);
            self.block(block);
            self.path.pop();
        }
    }

    fn block(&mut self, block: &Block) {
        // A quotation says what somebody said then; it is left as it is.
        if block.kind == BlockKind::Quote {
            return;
        }
        if block.kind == BlockKind::Heading {
            let level = block.attrs["level"].as_u64().unwrap_or(2);
            if self.history_level.is_some_and(|open| level <= open) {
                self.history_level = None;
            }
            if block.attrs["text"]
                .as_str()
                .is_some_and(scan::is_history_heading)
            {
                self.history_level = Some(level);
            }
        }
        if self.history_level.is_none() {
            self.texts(block);
        }
        self.blocks(&block.children);
    }

    fn texts(&mut self, block: &Block) {
        let attrs = &block.attrs;
        if let Some(text) = attrs["text"].as_str() {
            self.scan(text, None, false);
        }
        if let Some(code) = attrs["code"].as_str() {
            self.scan(code, None, true);
        }
        let header = attrs["header"].as_array();
        let header_words: String = header
            .into_iter()
            .flatten()
            .filter_map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        for cell in header.into_iter().flatten().filter_map(|c| c.as_str()) {
            self.scan(cell, None, false);
        }
        for row in attrs["rows"].as_array().into_iter().flatten() {
            let cells: Vec<&str> = row
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str())
                .collect();
            // A cell means what its row and its column say.
            let context = format!("{header_words} {}", cells.join(" "));
            for cell in cells {
                self.scan(cell, Some(&context), false);
            }
        }
    }

    fn scan(&mut self, text: &str, context: Option<&str>, code: bool) {
        for found in scan::scan(text, context, code, self.facts) {
            match found {
                scan::Found::Edit {
                    find,
                    replace,
                    fact,
                } => self.report.edits.push(Edit {
                    block: self.path.clone(),
                    find,
                    replace,
                    fact,
                }),
                scan::Found::Check { words } => self.report.check.push(Check {
                    block: self.path.clone(),
                    words,
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests;
