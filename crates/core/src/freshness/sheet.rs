//! The stored facts sheet and writing a report's edits into blocks.

use std::collections::HashSet;

use serde_json::Value;
use vyasa_common::AppError;

use super::{Edit, Fact, FactKind};
use crate::block::types::Block;

/// The site option that holds the facts sheet: a list of [`Fact`].
pub const SHEET_OPTION: &str = "facts_sheet";

/// The most entries a sheet holds.
const MAX_FACTS: usize = 500;

/// The longest value of an entry, in characters.
const MAX_VALUE: usize = 500;

/// The entries of a sheet as it is stored; `null` is the empty sheet.
///
/// # Errors
/// [`AppError::Validation`] for anything but a list of complete entries with
/// distinct ids, where a rename, and only a rename, has a former name.
pub fn check_sheet(value: &Value) -> Result<Vec<Fact>, AppError> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let facts: Vec<Fact> = serde_json::from_value(value.clone())
        .map_err(|err| AppError::validation(format!("invalid facts sheet: {err}")))?;
    if facts.len() > MAX_FACTS {
        return Err(AppError::validation(format!(
            "the facts sheet holds at most {MAX_FACTS} entries"
        )));
    }
    let mut ids = HashSet::new();
    for fact in &facts {
        let values = [&fact.id, &fact.subject, &fact.current, &fact.source];
        if values
            .into_iter()
            .chain(fact.former.as_ref())
            .any(|v| v.trim().is_empty() || v.chars().count() > MAX_VALUE)
        {
            return Err(AppError::validation(format!(
                "facts sheet entry {:?}: each value must be 1 to {MAX_VALUE} characters",
                fact.id
            )));
        }
        // The value is written into a block's text, which holds inline HTML.
        if fact.current.contains(['<', '>']) {
            return Err(AppError::validation(format!(
                "facts sheet entry {:?}: the current value cannot hold `<` or `>`",
                fact.id
            )));
        }
        if !ids.insert(fact.id.as_str()) {
            return Err(AppError::validation(format!(
                "facts sheet id {:?} is used twice",
                fact.id
            )));
        }
        if fact.former.is_some() != (fact.kind == FactKind::Rename) {
            return Err(AppError::validation(format!(
                "facts sheet entry {:?}: a rename, and only a rename, has a former name",
                fact.id
            )));
        }
    }
    Ok(facts)
}

/// Writes `edits` into `blocks`. Returns those that could not be written,
/// because their words are no longer in the block exactly once.
pub fn apply<'a>(blocks: &mut [Block], edits: &'a [Edit]) -> Vec<&'a Edit> {
    edits
        .iter()
        .filter(|edit| !block_at(blocks, &edit.block).is_some_and(|block| write(block, edit)))
        .collect()
}

fn block_at<'a>(blocks: &'a mut [Block], path: &[usize]) -> Option<&'a mut Block> {
    let (first, rest) = path.split_first()?;
    let block = blocks.get_mut(*first)?;
    if rest.is_empty() {
        Some(block)
    } else {
        block_at(&mut block.children, rest)
    }
}

/// Every string of `value`, however deeply in lists.
fn strings<'a>(value: &'a mut Value, out: &mut Vec<&'a mut String>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter_mut().for_each(|item| strings(item, out)),
        _ => {}
    }
}

/// Replaces the words of `edit` when they occur exactly once in what a report
/// reads of a block: its text, its code and its table cells.
fn write(block: &mut Block, edit: &Edit) -> bool {
    let Some(attrs) = block.attrs.as_object_mut() else {
        return false;
    };
    let mut texts = Vec::new();
    for (key, value) in attrs.iter_mut() {
        if matches!(key.as_str(), "text" | "code" | "header" | "rows") {
            strings(value, &mut texts);
        }
    }
    let count: usize = texts
        .iter()
        .map(|text| text.matches(edit.find.as_str()).count())
        .sum();
    if count != 1 {
        return false;
    }
    for text in texts {
        if text.contains(edit.find.as_str()) {
            *text = text.replacen(edit.find.as_str(), &edit.replace, 1);
        }
    }
    true
}
