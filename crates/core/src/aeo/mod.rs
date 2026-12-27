//! Checks on answer-engine text a model wrote for a post.
//!
//! A proposal may add three things and change nothing else: a direct answer
//! as the first paragraph, a group of questions and answers as the last
//! block, and an entry text for `llms.txt` (the meta key [`ENTRY_TEXT`]).
//! What code can see is checked here before a person ever sees the text:
//! only those parts were added, they have the agreed length and shape, and
//! every number, version and name in them stands in the post, in the block
//! the text says it comes from.
//!
//! Code cannot see a wrong relation between right words. The person who
//! accepts the proposal is the check for that.

pub(crate) mod facts;
pub(crate) mod text;

pub use text::block_text;

use std::collections::HashSet;
use std::fmt;
use std::ops::RangeInclusive;

use crate::block::{Block, BlockDocument, BlockKind};

/// Meta key of a post's entry text for `llms.txt`.
pub const ENTRY_TEXT: &str = "llms_text";
/// Words in a direct answer.
pub const ANSWER_WORDS: RangeInclusive<usize> = 40..=60;
/// Words in the answer to one question.
pub const FAQ_ANSWER_WORDS: RangeInclusive<usize> = 10..=60;
/// Questions in one group.
pub const FAQ_QUESTIONS: RangeInclusive<usize> = 3..=5;
/// Characters in an entry text.
pub const ENTRY_TEXT_CHARS: RangeInclusive<usize> = 60..=200;

/// The part of a proposal a problem is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// The direct answer.
    Answer,
    /// The heading of the question group.
    FaqHeading,
    /// One question with its answer, counted from 0.
    Question(usize),
    /// The entry text for `llms.txt`.
    EntryText,
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Answer => f.write_str("the direct answer"),
            Self::FaqHeading => f.write_str("the FAQ heading"),
            Self::Question(i) => write!(f, "question {}", i + 1),
            Self::EntryText => f.write_str("the entry text"),
        }
    }
}

/// Why a proposal is refused. The message is written for the model, which
/// gets it back to try again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The post is written in a script without spaces between words.
    UnsupportedLanguage,
    /// Something other than the allowed parts differs from the post.
    PostChanged,
    /// A meta key other than [`ENTRY_TEXT`] differs.
    MetaChanged(String),
    /// The proposed meta is not a JSON object.
    MetaNotObject,
    /// A part is not built the way the host builds it.
    Shape(Part),
    /// The question group does not hold 3 to 5 questions.
    QuestionCount(usize),
    /// A text is too short or too long.
    Length {
        /// Which text.
        part: Part,
        /// Its words, or characters for the entry text.
        found: usize,
        /// The allowed range, in the same unit.
        allowed: RangeInclusive<usize>,
    },
    /// A number, version or name that is not where it must be.
    UnknownFact {
        /// Which text.
        part: Part,
        /// The word.
        fact: String,
    },
    /// A part names no source block, or one that does not exist or is empty.
    Source(Part),
    /// The changed document is not a valid block document.
    Invalid(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedLanguage => {
                f.write_str("posts in a language written without spaces are not supported yet")
            }
            Self::PostChanged => f.write_str("the post itself must stay exactly as it is"),
            Self::MetaChanged(key) => write!(f, "the meta key `{key}` must not change"),
            Self::MetaNotObject => write!(f, "meta must be a JSON object"),
            Self::Shape(part) => write!(f, "{part} must be one paragraph of plain text"),
            Self::QuestionCount(n) => write!(
                f,
                "an FAQ needs {} to {} questions, this one has {n}",
                FAQ_QUESTIONS.start(),
                FAQ_QUESTIONS.end()
            ),
            Self::Length {
                part,
                found,
                allowed,
            } => {
                let unit = if *part == Part::EntryText {
                    "characters"
                } else {
                    "words"
                };
                write!(
                    f,
                    "{part} has {found} {unit}, it needs {} to {}",
                    allowed.start(),
                    allowed.end()
                )
            }
            Self::UnknownFact { part, fact } => write!(
                f,
                "`{fact}` in {part} is not in the text it is taken from; use only what the post says, in its own form"
            ),
            Self::Source(part) => write!(f, "{part} must name a block of the post that has text"),
            Self::Invalid(why) => write!(f, "the changed post is not valid: {why}"),
        }
    }
}

impl std::error::Error for Problem {}

/// The post a proposal is made for, as it was read.
#[derive(Clone, Copy, Debug)]
pub struct Post<'a> {
    /// Its title.
    pub title: &'a str,
    /// Its blocks.
    pub content: &'a BlockDocument,
    /// Its meta object.
    pub meta: &'a serde_json::Value,
}

/// The top-level blocks of the post that each part says it comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    /// Blocks of the direct answer.
    pub answer: Vec<usize>,
    /// The one block that answers each question, in order.
    pub questions: Vec<usize>,
    /// Blocks of the entry text.
    pub entry_text: Vec<usize>,
}

/// The blocks a changed document adds to the post.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Inserted<'a> {
    /// The new first paragraph.
    pub answer: Option<&'a Block>,
    /// The new last block, a group with the role `faq`.
    pub faq: Option<&'a Block>,
}

/// The text of a block and its children as a reader sees it, one piece per
/// line. This is the text a part's facts are looked up in.
#[must_use]
pub fn readable(block: &Block) -> String {
    text::block_text(block)
}

/// Whether `text` holds an HTML tag. Ask before escaping it: afterwards a
/// tag is text that readers would see.
#[must_use]
pub fn has_tags(text: &str) -> bool {
    text::has_markup(text)
}

/// Whether the checks can judge text written for this post. They count words
/// by the spaces between them, which some languages do not write.
#[must_use]
pub fn is_supported(content: &BlockDocument) -> bool {
    let all: String = content.blocks.iter().map(text::block_text).collect();
    !facts::is_unspaced(&all)
}

/// Runs every check on a proposal and returns all problems, so the model
/// can fix them in one go. An empty list means the proposal may be stored.
#[must_use]
pub fn check(
    post: Post<'_>,
    content: &BlockDocument,
    meta: &serde_json::Value,
    sources: &Sources,
) -> Vec<Problem> {
    if !is_supported(post.content) {
        return vec![Problem::UnsupportedLanguage];
    }
    let mut problems: Vec<Problem> = check_meta(post.meta, meta).err().into_iter().collect();
    let added = match inserted(post.content, content) {
        Ok(added) => added,
        Err(problem) => {
            problems.push(problem);
            return problems;
        }
    };
    if let Err(e) = content.validate() {
        problems.push(Problem::Invalid(e.to_string()));
    }
    if let Some(block) = added.answer {
        problems.extend(check_answer(post, block, &sources.answer));
    }
    if let Some(block) = added.faq {
        problems.extend(check_faq(post, block, &sources.questions));
    }
    let entry = |meta: &serde_json::Value| meta.get(ENTRY_TEXT).cloned();
    if entry(meta) != entry(post.meta) {
        match meta.get(ENTRY_TEXT).and_then(serde_json::Value::as_str) {
            Some(text) => problems.extend(check_entry_text(post, text, &sources.entry_text)),
            None => problems.push(Problem::Shape(Part::EntryText)),
        }
    }
    problems
}

/// Finds what `changed` adds to `base`: at most a paragraph before all
/// blocks and an FAQ group after them.
///
/// # Errors
/// [`Problem::PostChanged`] when the rest is not `base`, block for block.
pub fn inserted<'a>(
    base: &BlockDocument,
    changed: &'a BlockDocument,
) -> Result<Inserted<'a>, Problem> {
    if base.schema_version != changed.schema_version {
        return Err(Problem::PostChanged);
    }
    let (mut rest, mut added) = (changed.blocks.as_slice(), Inserted::default());
    let extra = rest
        .len()
        .checked_sub(base.blocks.len())
        .ok_or(Problem::PostChanged)?;
    if extra > 0 {
        if let Some((last, before)) = rest.split_last().filter(|(b, _)| is_faq_group(b)) {
            added.faq = Some(last);
            rest = before;
        }
    }
    if rest.len() > base.blocks.len() {
        if let Some((first, after)) = rest
            .split_first()
            .filter(|(b, _)| b.kind == BlockKind::Paragraph)
        {
            added.answer = Some(first);
            rest = after;
        }
    }
    if rest == base.blocks.as_slice() {
        return Ok(added);
    }
    // A post that already ends in an FAQ can still get an answer: its own
    // last group is not the new one.
    match changed.blocks.split_first() {
        Some((first, after)) if first.kind == BlockKind::Paragraph && after == base.blocks => {
            Ok(Inserted {
                answer: Some(first),
                faq: None,
            })
        }
        _ => Err(Problem::PostChanged),
    }
}

/// Compares two meta objects, leaving out [`ENTRY_TEXT`].
///
/// # Errors
/// [`Problem::MetaNotObject`] when `changed` is not an object, else
/// [`Problem::MetaChanged`] with the first key that differs.
pub fn check_meta(base: &serde_json::Value, changed: &serde_json::Value) -> Result<(), Problem> {
    let empty = serde_json::Map::new();
    let base = base.as_object().unwrap_or(&empty);
    let changed = changed.as_object().ok_or(Problem::MetaNotObject)?;
    base.keys()
        .chain(changed.keys())
        .find(|key| *key != ENTRY_TEXT && base.get(*key) != changed.get(*key))
        .map_or(Ok(()), |key| Err(Problem::MetaChanged(key.clone())))
}

/// Checks a direct answer: one plain paragraph of 40 to 60 words, whose
/// facts stand in the title or in the blocks it names.
#[must_use]
pub fn check_answer(post: Post<'_>, block: &Block, sources: &[usize]) -> Vec<Problem> {
    let part = Part::Answer;
    let Some(answer) = plain_text(block, BlockKind::Paragraph, "text", &[]) else {
        return vec![Problem::Shape(part)];
    };
    let mut problems = check_words(part, &answer, ANSWER_WORDS);
    problems.extend(check_backing(post, part, &answer, sources));
    problems
}

/// Checks an FAQ group: a level 2 heading, then 3 to 5 questions, each
/// answered in one plain paragraph of 10 to 60 words whose facts stand in
/// the one block named for it.
#[must_use]
pub fn check_faq(post: Post<'_>, group: &Block, sources: &[usize]) -> Vec<Problem> {
    let whole_post = words_of(post, None);
    let Some((heading, questions)) = group.children.split_first() else {
        return vec![Problem::QuestionCount(0)];
    };
    let mut problems = Vec::new();
    let level_two = heading
        .attrs
        .get("level")
        .and_then(serde_json::Value::as_u64)
        == Some(2);
    match plain_text(heading, BlockKind::Heading, "text", &["level"]).filter(|_| level_two) {
        Some(text) => problems.extend(unknown(Part::FaqHeading, &text, &whole_post)),
        None => problems.push(Problem::Shape(Part::FaqHeading)),
    }
    if !FAQ_QUESTIONS.contains(&questions.len()) {
        problems.push(Problem::QuestionCount(questions.len()));
    }
    for (i, details) in questions.iter().enumerate() {
        let part = Part::Question(i);
        let question = plain_text(details, BlockKind::Details, "summary", &[]);
        let answer = match details.children.as_slice() {
            [only] => plain_text(only, BlockKind::Paragraph, "text", &[]),
            _ => None,
        };
        let (Some(question), Some(answer)) = (question, answer) else {
            problems.push(Problem::Shape(part));
            continue;
        };
        problems.extend(unknown(part, &question, &whole_post));
        problems.extend(check_words(part, &answer, FAQ_ANSWER_WORDS));
        let known = sources
            .get(i)
            .and_then(|index| post.content.blocks.get(*index))
            .map(|block| facts::words(&text::block_text(block)))
            .filter(|words| !words.is_empty());
        match known {
            Some(known) => problems.extend(unknown(part, &answer, &known)),
            None => problems.push(Problem::Source(part)),
        }
    }
    problems
}

/// Checks an entry text: one line of 60 to 200 characters, whose facts
/// stand in the title or in the blocks it names.
#[must_use]
pub fn check_entry_text(post: Post<'_>, entry: &str, sources: &[usize]) -> Vec<Problem> {
    let part = Part::EntryText;
    if entry.contains(char::is_control) || text::has_markup(entry) {
        return vec![Problem::Shape(part)];
    }
    let found = entry.trim().chars().count();
    let mut problems = Vec::new();
    if !ENTRY_TEXT_CHARS.contains(&found) {
        problems.push(Problem::Length {
            part,
            found,
            allowed: ENTRY_TEXT_CHARS,
        });
    }
    problems.extend(check_backing(post, part, entry, sources));
    problems
}

fn is_faq_group(block: &Block) -> bool {
    block.kind == BlockKind::Group && block.attrs == serde_json::json!({"role": "faq"})
}

/// The words of a block the host built: of `kind`, with its text in `key`,
/// on one line, without markup, and with no attribute that is not known.
fn plain_text(block: &Block, kind: BlockKind, key: &str, others: &[&str]) -> Option<String> {
    let attrs = block.attrs.as_object()?;
    let html = attrs.get(key)?.as_str()?;
    let known = attrs
        .keys()
        .all(|k| k == key || others.contains(&k.as_str()));
    let leaf = block.children.is_empty() || kind == BlockKind::Details;
    (block.kind == kind
        && known
        && leaf
        && !html.trim().is_empty()
        && !html.contains(char::is_control)
        && !text::has_markup(html))
    .then(|| text::plain(html))
}

fn check_words(part: Part, text: &str, allowed: RangeInclusive<usize>) -> Vec<Problem> {
    let found = text.split_whitespace().count();
    if allowed.contains(&found) {
        return Vec::new();
    }
    vec![Problem::Length {
        part,
        found,
        allowed,
    }]
}

/// The facts of `text` must stand in the title or in the blocks it names.
fn check_backing(post: Post<'_>, part: Part, text: &str, sources: &[usize]) -> Vec<Problem> {
    let has_text = |index: &usize| {
        let block = post.content.blocks.get(*index);
        block.is_some_and(|b| !text::block_text(b).is_empty())
    };
    if sources.is_empty() || !sources.iter().all(has_text) {
        return vec![Problem::Source(part)];
    }
    unknown(part, text, &words_of(post, Some(sources)))
}

/// The words of the title and of the named blocks, or of all blocks.
fn words_of(post: Post<'_>, sources: Option<&[usize]>) -> HashSet<String> {
    let mut words = facts::words(post.title);
    for (i, block) in post.content.blocks.iter().enumerate() {
        if sources.is_none_or(|named| named.contains(&i)) {
            words.extend(facts::words(&text::block_text(block)));
        }
    }
    words
}

fn unknown(part: Part, text: &str, known: &HashSet<String>) -> Vec<Problem> {
    facts::facts(text)
        .into_iter()
        .filter(|fact| !known.contains(fact))
        .map(|fact| Problem::UnknownFact { part, fact })
        .collect()
}

#[cfg(test)]
mod tests;
