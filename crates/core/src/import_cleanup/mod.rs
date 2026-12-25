//! Repairs to an imported post (A11.9). The model only chooses which blocks to
//! repair; every change to the text is made here, and a repair that would lose a
//! word, a link or an image is refused.

mod html;
mod repair;
mod report;
mod texts;

pub use report::{links, Addresses};
use serde::{Deserialize, Serialize};
pub use texts::{post_text, set_alt, set_library_alt, ungrounded, unnamed_images, UnnamedImage};

use crate::block::{Block, BlockKind};

/// One repair the model asks for. Blocks are counted from 0 at the top level
/// of the post as it was given.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Repair {
    /// A wholly bold paragraph is a heading.
    FakeHeading {
        /// The paragraph.
        block: usize,
        /// Heading level, 2 to 6.
        level: u8,
    },
    /// Paragraphs of typed lines are a list.
    List {
        /// First paragraph.
        first: usize,
        /// Last paragraph.
        last: usize,
        /// Whether the typed marks are numbers.
        ordered: bool,
    },
    /// Paragraphs are code.
    Code {
        /// First paragraph.
        first: usize,
        /// Last paragraph.
        last: usize,
    },
    /// Blocks are one shortcode with a matching block.
    Shortcode {
        /// First block.
        first: usize,
        /// Last block.
        last: usize,
    },
}

impl Repair {
    fn range(&self) -> (usize, usize) {
        match *self {
            Self::FakeHeading { block, .. } => (block, block),
            Self::List { first, last, .. }
            | Self::Code { first, last }
            | Self::Shortcode { first, last } => (first, last),
        }
    }

    fn make(&self, blocks: &[Block]) -> Result<Vec<Block>, &'static str> {
        match *self {
            Self::FakeHeading { level, .. } => match blocks {
                [one] => repair::heading(one, level),
                _ => Err("not one block"),
            },
            Self::List { ordered, .. } => repair::list(blocks, ordered),
            Self::Code { .. } => repair::code(blocks),
            Self::Shortcode { .. } => repair::shortcode(blocks),
        }
    }
}

/// Something left for a person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Left {
    /// Position of the block in the repaired post.
    pub block: usize,
    /// What was left and why.
    pub reason: String,
}

/// The post after all repairs.
#[derive(Clone, Debug)]
pub struct Cleaned {
    /// The repaired blocks.
    pub blocks: Vec<Block>,
    /// What a person still has to look at, in post order.
    pub left: Vec<Left>,
}

/// A paragraph that shows nothing: no words, image or link.
fn is_empty_paragraph(block: &Block) -> bool {
    block.kind == BlockKind::Paragraph
        && block.children.is_empty()
        && block.attrs["text"].as_str().is_some_and(|text| {
            !html::has_tag_beyond(text, &["br", "b", "i", "em", "strong"])
                && html::plain(text).trim().is_empty()
        })
}

/// Make the repairs, drop empty paragraphs, move old addresses and report what
/// is left.
#[must_use]
pub fn apply(blocks: &[Block], repairs: &[Repair], addresses: &Addresses) -> Cleaned {
    let mut claimed: Vec<Option<usize>> = vec![None; blocks.len()];
    let mut made = Vec::new();
    let mut refused = Vec::new();
    for repair in repairs {
        let (first, last) = repair.range();
        let free = first <= last
            && claimed
                .get(first..=last)
                .is_some_and(|c| c.iter().all(Option::is_none));
        let result = if free {
            repair.make(&blocks[first..=last])
        } else {
            Err("no such blocks, or already repaired")
        };
        match result {
            Ok(new) => {
                claimed[first..=last].fill(Some(made.len()));
                made.push(new);
            }
            Err(reason) => refused.push((first, reason)),
        }
    }

    let mut out: Vec<Block> = Vec::new();
    let mut moved_to = Vec::with_capacity(blocks.len());
    let mut previous = None;
    for (block, claim) in blocks.iter().zip(&claimed) {
        match claim {
            Some(at) if previous == Some(*at) => moved_to.push(out.len().saturating_sub(1)),
            Some(at) => {
                moved_to.push(out.len());
                out.extend(made[*at].iter().cloned());
            }
            None => {
                moved_to.push(out.len());
                if !is_empty_paragraph(block) {
                    out.push(block.clone());
                }
            }
        }
        previous = *claim;
    }

    let end = out.len().saturating_sub(1);
    let mut left: Vec<Left> = refused
        .into_iter()
        .map(|(at, reason)| Left {
            block: moved_to.get(at).map_or(end, |to| (*to).min(end)),
            reason: reason.to_string(),
        })
        .collect();
    for (at, block) in out.iter_mut().enumerate() {
        for address in addresses.rewrite(block) {
            left.push(Left {
                block: at,
                reason: format!("old address without a new one: {address}"),
            });
        }
        if let Some(shortcode) = report::shortcode_left(block) {
            if !left.iter().any(|l| l.block == at) {
                left.push(Left {
                    block: at,
                    reason: format!("shortcode without a matching block: {shortcode}"),
                });
            }
        }
    }
    left.sort_by_key(|l| l.block);
    Cleaned { blocks: out, left }
}

#[cfg(test)]
mod tests;
