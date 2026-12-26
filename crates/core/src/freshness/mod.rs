//! Content freshness by rules: compares one post with the site's facts sheet.
//!
//! An edit is proposed only for a value that the sheet shows to be old, and
//! writes only what the cited entry holds. A version or a price that no entry
//! covers is listed to be checked, without an edit. No model, no network.

mod scan;
mod sheet;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::block::types::{Block, BlockKind};

pub use sheet::{apply, check_sheet, SHEET_OPTION};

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
/// An entry whose `from` is after `today` changes nothing yet, though its value
/// is not taken for an old one. From that day it replaces the entry of the same
/// kind and subject. With an empty sheet the report can only list values.
#[must_use]
pub fn find(blocks: &[Block], facts: &[Fact], today: NaiveDate) -> Report {
    let (later, started): (Vec<&Fact>, Vec<&Fact>) = facts
        .iter()
        .partition(|f| f.from.is_some_and(|from| from > today));
    let active: Vec<&Fact> = started
        .iter()
        .copied()
        .filter(|old| {
            !started.iter().any(|new| {
                new.kind == old.kind && new.subject == old.subject && new.from > old.from
            })
        })
        .collect();
    let mut walk = Walk {
        sheet: scan::Sheet {
            active: &active,
            later: &later,
        },
        report: Report::default(),
        path: Vec::new(),
        history_level: None,
    };
    walk.blocks(blocks);
    walk.report
}

/// The most edits one run writes. A post with more lists the rest to check.
pub const MAX_EDITS: usize = 500;

/// Compares `blocks` with `facts` and writes the changes into them.
///
/// The report's edits are those that were written, at most `max_edits`. The
/// others are listed to check, after the values that no entry covers.
#[must_use]
pub fn correct(blocks: &mut [Block], facts: &[Fact], today: NaiveDate, max_edits: usize) -> Report {
    let mut report = find(blocks, facts, today);
    let over = report.edits.split_off(report.edits.len().min(max_edits));
    let skipped = apply(blocks, &report.edits);
    let unwritten: Vec<Check> = skipped
        .iter()
        .copied()
        .chain(&over)
        .map(|e| Check {
            block: e.block.clone(),
            words: e.find.clone(),
        })
        .collect();
    let edits = report
        .edits
        .iter()
        .filter(|edit| !skipped.contains(edit))
        .cloned()
        .collect();
    report.edits = edits;
    report.check.extend(unwritten);
    report
}

struct Walk<'a> {
    sheet: scan::Sheet<'a>,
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
        // A heading inside a list or a box ends with it.
        let open = self.history_level;
        self.blocks(&block.children);
        self.history_level = open;
    }

    fn texts(&mut self, block: &Block) {
        let attrs = &block.attrs;
        if let Some(text) = attrs["text"].as_str() {
            self.scan(text, None, false);
        }
        if let Some(code) = attrs["code"].as_str() {
            self.scan(code, None, true);
        }
        self.table(block);
    }

    fn table(&mut self, block: &Block) {
        let strings = |value: &serde_json::Value| -> Vec<String> {
            value
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| c.as_str().unwrap_or_default().to_owned())
                .collect()
        };
        let header = strings(&block.attrs["header"]);
        let rows: Vec<Vec<String>> = block.attrs["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .map(strings)
            .collect();
        let mut found = Vec::new();
        for cell in &header {
            found.extend(scan::scan(cell, None, false, &self.sheet));
        }
        for cells in &rows {
            // A label with a number in it is a value, not the name of a row.
            let label = cells
                .first()
                .filter(|c| !c.chars().any(|c| c.is_ascii_digit()));
            for (column, cell) in cells.iter().enumerate() {
                let mut context = header.get(column).cloned().unwrap_or_default();
                if let Some(label) = label {
                    for part in [Some(label), header.first()].into_iter().flatten() {
                        context.push(' ');
                        context.push_str(part);
                    }
                }
                found.extend(scan::scan(cell, Some(&context), false, &self.sheet));
            }
        }
        // The words to find must be alone in the whole table, not only in a cell.
        for found in found {
            match found {
                scan::Found::Edit { find, .. }
                    if header
                        .iter()
                        .chain(rows.iter().flatten())
                        .map(|c| c.matches(find.as_str()).count())
                        .sum::<usize>()
                        != 1 =>
                {
                    self.push(scan::Found::Check { words: find });
                }
                found => self.push(found),
            }
        }
    }

    fn scan(&mut self, text: &str, context: Option<&str>, code: bool) {
        for found in scan::scan(text, context, code, &self.sheet) {
            self.push(found);
        }
    }

    fn push(&mut self, found: scan::Found) {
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

#[cfg(test)]
mod tests;
