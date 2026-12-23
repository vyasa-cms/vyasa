//! Accessibility rules for a page, and the checks on repairs of what they
//! find.
//!
//! [`faults`] names every place on a page that breaks one of four rules.
//! Code repairs what needs no judgement ([`heading_repairs`],
//! [`library_alt_repairs`]). For the rest somebody has to find words, and an
//! [`Answer`] says which. An answer is one of a few small changes and never a
//! new version of the block, so a repair cannot rewrite a sentence.
//!
//! [`check_answer`] looks at one answer, [`apply`] puts the answers into the
//! page, and [`check_repaired`] compares the page before and after: taking
//! each repair back at its own place must give the page there was.
//!
//! An author can say that a rule does not apply. `decorative` on an image
//! means it has no meaning to describe, `layout` on a table means that it
//! has no columns to name. The rules leave marked blocks alone.
//!
//! Code cannot see whether an alternative text is true of the picture. The
//! person who accepts the repair is the check for that.

mod links;

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde_json::Value;

use crate::aeo::facts;
use crate::aeo::text::{block_text, has_markup, plain};
use crate::block::{Block, BlockDocument, BlockKind};

/// Characters in an alternative text. Some screen readers cut a longer one.
pub const MAX_ALT_CHARS: usize = 125;

/// Link words that say nothing without the sentence around them. English
/// only.
const VAGUE: [&str; 4] = ["here", "click here", "read more", "this"];

/// Words in file names that cameras, phones and editors give.
const EMPTY_NAMES: [&str; 28] = [
    "bild",
    "copy",
    "download",
    "dsc",
    "dscf",
    "dscn",
    "edited",
    "file",
    "final",
    "foto",
    "gopr",
    "image",
    "img",
    "mvimg",
    "photo",
    "pic",
    "picture",
    "pxl",
    "scaled",
    "scan",
    "screen",
    "screenshot",
    "shot",
    "signal",
    "unnamed",
    "untitled",
    "vid",
    "whatsapp",
];

/// A rule a page can break.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rule {
    /// An image without an alternative text.
    MissingAlt,
    /// A heading more than one level below the one before it.
    SkippedHeading,
    /// A table that does not name its columns.
    TableWithoutHeader,
    /// A link whose words do not say where it goes.
    VagueLink,
}

impl Rule {
    /// The name of the rule in results and evaluations.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingAlt => "missing_alt",
            Self::SkippedHeading => "skipped_heading",
            Self::TableWithoutHeader => "table_without_header",
            Self::VagueLink => "vague_link",
        }
    }
}

/// One place on a page that breaks a rule.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Fault {
    /// The rule.
    pub rule: Rule,
    /// The block, as the indexes that lead to it: `[3, 0]` is the first
    /// child of the fourth block.
    pub path: Vec<usize>,
    /// Which link of the block, counted from 0. Only for
    /// [`Rule::VagueLink`]; a button is its own link 0.
    pub link: Option<usize>,
}

/// What is done about a fault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The heading gets this level.
    Level(u8),
    /// The link gets these words, as plain text.
    LinkWords(String),
    /// The link moves onto these words of the same block.
    MoveLink(String),
    /// The first row becomes the header.
    FirstRow,
    /// The table gets this header, one plain text for each column.
    Header(Vec<String>),
    /// The image gets this alternative text.
    Alt(String),
    /// The image is marked as decoration.
    Decorative,
    /// The table is marked as layout.
    Layout,
    /// Nothing known says what the image shows. It stays as it is, for a
    /// person to describe.
    NoFacts,
}

impl Answer {
    fn rule(&self) -> Rule {
        match self {
            Self::Level(_) => Rule::SkippedHeading,
            Self::LinkWords(_) | Self::MoveLink(_) => Rule::VagueLink,
            Self::FirstRow | Self::Header(_) | Self::Layout => Rule::TableWithoutHeader,
            Self::Alt(_) | Self::Decorative | Self::NoFacts => Rule::MissingAlt,
        }
    }
}

/// A fault and what is done about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settled {
    /// The fault.
    pub fault: Fault,
    /// What is done about it.
    pub answer: Answer,
}

/// Why an answer or a repaired page is refused. The message is written for
/// the model, which gets it back to try again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// There is no such fault on the page.
    NoSuchFault,
    /// The answer is for another rule.
    WrongAnswer(Rule),
    /// The fault already has an answer.
    AlreadySettled,
    /// The text is empty.
    Blank,
    /// The text holds a line break or another control character.
    NotOneLine,
    /// The text holds a tag; these places take words only.
    Markup,
    /// A number, version or name that is not in the sources.
    UnknownFact(String),
    /// The new link words are vague too.
    StillVague(String),
    /// The words to link are not in the block as plain text.
    WordsNotFound(String),
    /// The words to link are in the block more than once.
    WordsNotUnique(String),
    /// The link would trade places with another one.
    LinksOutOfOrder,
    /// A button is a link as a whole and has no words to move onto.
    ButtonCannotMove,
    /// Two links have the same words and go to different places.
    SameWords(String),
    /// The alternative text is too long.
    AltTooLong(usize),
    /// The alternative text says what the caption says.
    AltIsCaption,
    /// The alternative text is the file name.
    AltIsFileName,
    /// Nothing known says what the image shows.
    ImageWithoutFacts,
    /// The header does not have one name for each column.
    HeaderCount {
        /// Names in the header.
        names: usize,
        /// Cells in the widest row.
        columns: usize,
    },
    /// A column has no name.
    HeaderBlank(usize),
    /// Two columns have the same name.
    HeaderTwice(String),
    /// The table has no row left after its first.
    OnlyOneRow,
    /// A part of the page changed that no repair touches.
    Changed(&'static str),
    /// A link goes to another place, or the links changed their order.
    TargetsChanged,
    /// The repaired page is not a valid document.
    Invalid(String),
    /// A repaired or a new fault is on the repaired page.
    Faulty(Fault),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchFault => f.write_str("there is no such fault on the page"),
            Self::WrongAnswer(rule) => {
                write!(
                    f,
                    "this does not repair a fault of the rule {}",
                    rule.as_str()
                )
            }
            Self::AlreadySettled => f.write_str("this fault already has an answer"),
            Self::Blank => f.write_str("the text is empty"),
            Self::NotOneLine => f.write_str("the text must be one line"),
            Self::Markup => f.write_str("the text must be plain words, without HTML tags"),
            Self::UnknownFact(fact) => write!(
                f,
                "`{fact}` is not in the page or the facts given for this fault; use only what \
                 they say, in their own form"
            ),
            Self::StillVague(words) => write!(
                f,
                "`{words}` does not say where the link goes; name what the reader finds there"
            ),
            Self::WordsNotFound(words) => write!(
                f,
                "`{words}` is not in this block as plain text outside links and code; copy the \
                 words exactly, or give the link new words"
            ),
            Self::WordsNotUnique(words) => write!(
                f,
                "`{words}` is in this block more than once; choose words that are there once"
            ),
            Self::LinksOutOfOrder => f.write_str(
                "the link would trade places with another link; choose words between its \
                 neighbours",
            ),
            Self::ButtonCannotMove => {
                f.write_str("a button cannot move onto other words; give it new words")
            }
            Self::SameWords(words) => write!(
                f,
                "two links on the page say `{words}` and go to different places; say what is \
                 different about this one"
            ),
            Self::AltTooLong(chars) => write!(
                f,
                "the alternative text has {chars} characters; use at most {MAX_ALT_CHARS}"
            ),
            Self::AltIsCaption => f.write_str(
                "the alternative text repeats the caption, which is read out anyway; say what \
                 the image shows",
            ),
            Self::AltIsFileName => {
                f.write_str("the alternative text is the file name; say what the image shows")
            }
            Self::ImageWithoutFacts => f.write_str(
                "nothing says what this image shows: it has no caption and its file name says \
                 nothing; leave it for a person",
            ),
            Self::HeaderCount { names, columns } => write!(
                f,
                "the header has {names} names and the table has {columns} columns; give one \
                 name for each column"
            ),
            Self::HeaderBlank(column) => {
                write!(f, "column {} has no name in the header", column + 1)
            }
            Self::HeaderTwice(name) => {
                write!(f, "two columns are named `{name}`; give each its own name")
            }
            Self::OnlyOneRow => {
                f.write_str("the table has only one row, so its first row is not a header")
            }
            Self::Changed(part) => write!(f, "the {part} changed, and no repair touches it"),
            Self::TargetsChanged => {
                f.write_str("the links no longer go to the same places in the same order")
            }
            Self::Invalid(why) => write!(f, "the repaired page is not valid: {why}"),
            Self::Faulty(fault) => write!(
                f,
                "block {:?} breaks the rule {} after the repair",
                fault.path,
                fault.rule.as_str()
            ),
        }
    }
}

impl std::error::Error for Problem {}

/// Every fault on a page, in reading order. Raw HTML, plugin attributes and
/// the content of a pattern are not looked at.
#[must_use]
pub fn faults(doc: &BlockDocument) -> Vec<Fault> {
    let mut out = Vec::new();
    // The title is the page's first level.
    let mut last = 1_u8;
    walk(doc, &mut |path, block| {
        let mut add = |rule, link| {
            out.push(Fault {
                rule,
                path: path.to_vec(),
                link,
            });
        };
        if block.kind == BlockKind::Heading {
            let level = level(block);
            if level > last.saturating_add(1) {
                add(Rule::SkippedHeading, None);
            }
            last = level;
        }
        if lacks_alt(block) {
            add(Rule::MissingAlt, None);
        }
        if lacks_header(block) {
            add(Rule::TableWithoutHeader, None);
        }
        for (number, link) in links::links(block).iter().enumerate() {
            if VAGUE.contains(&folded(&link.words).as_str()) {
                add(Rule::VagueLink, Some(number));
            }
        }
    });
    out
}

/// The levels that put the headings of a page in order and keep its outline.
/// A heading goes at most one level below the one it stands under, and
/// headings of one level under the same heading stay on one level. So a
/// heading can be among them that is no fault itself: when an `h4` becomes an
/// `h3`, the `h4` after it does too, and an `h5` below it becomes an `h4`.
/// Headings that are in order already are left alone.
#[must_use]
pub fn heading_repairs(doc: &BlockDocument) -> Vec<Settled> {
    let mut out = Vec::new();
    // The headings the current one can stand under or beside, outermost
    // first, each with its level before and after.
    let mut open: Vec<(u8, u8)> = Vec::new();
    walk(doc, &mut |path, block| {
        if block.kind == BlockKind::Heading {
            let old = level(block);
            while open.last().is_some_and(|&(before, _)| before > old) {
                open.pop();
            }
            let new = match open.last() {
                Some(&(before, after)) if before == old => after,
                Some(&(_, after)) => old.min(after.saturating_add(1)),
                // Under the title, the page's first level.
                None => old.min(2),
            };
            if open.last().is_none_or(|&(before, _)| before < old) {
                open.push((old, new));
            }
            if new != old {
                out.push(Settled {
                    fault: Fault {
                        rule: Rule::SkippedHeading,
                        path: path.to_vec(),
                        link: None,
                    },
                    answer: Answer::Level(new),
                });
            }
        }
    });
    out
}

/// The alternative texts the media library already has for images without
/// one, by media id.
#[must_use]
pub fn library_alt_repairs<S: std::hash::BuildHasher>(
    doc: &BlockDocument,
    library: &HashMap<u64, String, S>,
) -> Vec<Settled> {
    let mut out = Vec::new();
    walk(doc, &mut |path, block| {
        let id = block.attrs.get("mediaId").and_then(Value::as_u64);
        let alt = id.and_then(|id| library.get(&id)).map(|alt| alt.trim());
        if let Some(alt) = alt.filter(|alt| !alt.is_empty() && lacks_alt(block)) {
            out.push(Settled {
                fault: Fault {
                    rule: Rule::MissingAlt,
                    path: path.to_vec(),
                    link: None,
                },
                answer: Answer::Alt(alt.to_owned()),
            });
        }
    });
    out
}

/// A block's inline HTML, for example a caption, as plain text.
#[must_use]
pub fn plain_text(html: &str) -> String {
    plain(html)
}

/// The block a fault is in.
#[must_use]
pub fn faulty_block<'a>(doc: &'a BlockDocument, fault: &Fault) -> Option<&'a Block> {
    block_at(&doc.blocks, &fault.path)
}

/// A link as a reader meets it: its words, and the address it goes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkText {
    /// The words, as plain text.
    pub words: String,
    /// The address, as the page has it.
    pub target: String,
}

/// The link of a [`Rule::VagueLink`] fault.
#[must_use]
pub fn faulty_link(doc: &BlockDocument, fault: &Fault) -> Option<LinkText> {
    let number = fault.link?;
    let all = links::links(faulty_block(doc, fault)?);
    all.into_iter().nth(number).map(|link| LinkText {
        words: link.words,
        target: link.target,
    })
}

/// The first `limit` rows of a table without a header, as plain text.
#[must_use]
pub fn table_rows(block: &Block, limit: usize) -> Vec<Vec<String>> {
    let rows = block.attrs.get("rows").and_then(Value::as_array);
    rows.into_iter()
        .flatten()
        .take(limit)
        .map(|row| {
            let cells = row.as_array().into_iter().flatten();
            cells.map(|c| plain(c.as_str().unwrap_or(""))).collect()
        })
        .collect()
}

/// What is known besides the page's content, for one fault.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sources<'a> {
    /// The page's title.
    pub title: &'a str,
    /// The page's excerpt.
    pub excerpt: &'a str,
    /// The caption the media library has for the image.
    pub library_caption: &'a str,
    /// The image's file name.
    pub file_name: &'a str,
    /// Title of the page the link goes to, when it is on this site.
    pub target_title: &'a str,
    /// Excerpt of that page.
    pub target_excerpt: &'a str,
}

/// Checks the answer to one fault of `doc` on its own. Returns everything
/// that is wrong with it.
#[must_use]
pub fn check_answer(doc: &BlockDocument, settled: &Settled, sources: &Sources) -> Vec<Problem> {
    let Settled { fault, answer } = settled;
    if answer.rule() != fault.rule {
        return vec![Problem::WrongAnswer(fault.rule)];
    }
    let block = match block_at(&doc.blocks, &fault.path) {
        Some(block) if faults(doc).contains(fault) => block,
        _ => return vec![Problem::NoSuchFault],
    };
    let mut known: HashSet<String> = facts::words(sources.title);
    known.extend(facts::words(sources.excerpt));
    for block in &doc.blocks {
        known.extend(facts::words(&block_text(block)));
    }
    match answer {
        Answer::LinkWords(words) => {
            known.extend(facts::words(sources.target_title));
            known.extend(facts::words(sources.target_excerpt));
            let mut out = check_text(words, &known);
            if is_vague(words) {
                out.push(Problem::StillVague(words.clone()));
            }
            out
        }
        Answer::MoveLink(words) => {
            let mut out: Vec<Problem> = check_line(words).into_iter().collect();
            if is_vague(words) {
                out.push(Problem::StillVague(words.clone()));
            }
            if out.is_empty() {
                out.extend(place_for(block, fault.link.unwrap_or(0), words).err());
            }
            out
        }
        Answer::Alt(alt) => {
            known.extend(facts::words(sources.library_caption));
            known.extend(facts::words(&file_words(sources.file_name).join(" ")));
            check_alt(block, alt, sources, &known)
        }
        Answer::FirstRow => check_first_row(block),
        Answer::Header(names) => {
            let mut out: Vec<Problem> = names
                .iter()
                .filter(|name| !name.trim().is_empty())
                .flat_map(|name| check_text(name, &known))
                .collect();
            out.extend(check_header(names, columns(block)));
            out
        }
        Answer::Level(_) | Answer::Decorative | Answer::Layout | Answer::NoFacts => Vec::new(),
    }
}

/// Puts the answers into a page.
///
/// # Errors
///
/// Returns the first answer's [`Problem`] that has no place on the page.
pub fn apply(doc: &BlockDocument, settled: &[Settled]) -> Result<BlockDocument, Problem> {
    let mut seen = HashSet::new();
    for one in settled {
        if one.answer.rule() != one.fault.rule {
            return Err(Problem::WrongAnswer(one.fault.rule));
        }
        if !seen.insert(&one.fault) {
            return Err(Problem::AlreadySettled);
        }
    }
    let mut out = doc.clone();
    for one in links_from_the_back(settled) {
        let block = block_at_mut(&mut out.blocks, &one.fault.path).ok_or(Problem::NoSuchFault)?;
        apply_one(block, one)?;
    }
    Ok(out)
}

/// The answers with the links first, the last link of a block before the one
/// ahead of it: so a link keeps its number until it is its turn, and a table
/// keeps its rows.
fn links_from_the_back(settled: &[Settled]) -> Vec<&Settled> {
    let mut out: Vec<&Settled> = settled.iter().collect();
    out.sort_by_key(|one| std::cmp::Reverse(one.fault.link));
    out
}

fn apply_one(block: &mut Block, settled: &Settled) -> Result<(), Problem> {
    let fits = match settled.fault.rule {
        Rule::MissingAlt => lacks_alt(block),
        Rule::SkippedHeading => block.kind == BlockKind::Heading,
        Rule::TableWithoutHeader => lacks_header(block),
        Rule::VagueLink => settled
            .fault
            .link
            .is_some_and(|number| number < links::links(block).len()),
    };
    if !fits {
        return Err(Problem::NoSuchFault);
    }
    let number = settled.fault.link.unwrap_or(0);
    match &settled.answer {
        Answer::Level(level) => block.attrs["level"] = Value::from(*level),
        Answer::LinkWords(words) => links::set_words(block, number, words.trim()),
        Answer::MoveLink(words) => {
            let (from, to) = place_for(block, number, words)?;
            links::move_to(block, &from, &to);
        }
        Answer::FirstRow => {
            if let Some(problem) = check_first_row(block).into_iter().next() {
                return Err(problem);
            }
            if let Some(rows) = block.attrs.get_mut("rows").and_then(Value::as_array_mut) {
                let first = rows.remove(0);
                block.attrs["header"] = first;
            }
        }
        Answer::Header(names) => {
            let escaped = names
                .iter()
                .map(|name| crate::docs_bundles::chrome::escape(name.trim()));
            block.attrs["header"] = escaped.collect();
        }
        Answer::Alt(alt) => block.attrs["alt"] = Value::from(alt.trim()),
        Answer::Decorative => block.attrs["decorative"] = Value::Bool(true),
        Answer::Layout => block.attrs["layout"] = Value::Bool(true),
        Answer::NoFacts => {}
    }
    Ok(())
}

/// A page as its author sees it.
#[derive(Clone, Copy, Debug)]
pub struct Page<'a> {
    /// The title.
    pub title: &'a str,
    /// The slug.
    pub slug: &'a str,
    /// The excerpt.
    pub excerpt: &'a str,
    /// The status.
    pub status: &'a str,
    /// The meta values.
    pub meta: &'a Value,
    /// The content.
    pub content: &'a BlockDocument,
}

/// Compares a page before and after its repair. Returns everything that is
/// wrong, and nothing when the answers in `settled` are the only difference,
/// every link still goes where it went, and the page is valid and free of
/// the repaired faults and of new ones.
#[must_use]
pub fn check_repaired(before: &Page, after: &Page, settled: &[Settled]) -> Vec<Problem> {
    let mut out: Vec<Problem> = [
        ("title", before.title == after.title),
        ("slug", before.slug == after.slug),
        ("excerpt", before.excerpt == after.excerpt),
        ("status", before.status == after.status),
        ("meta", before.meta == after.meta),
        ("content", undo(before.content, after.content, settled)),
    ]
    .into_iter()
    .filter(|(_, same)| !same)
    .map(|(part, _)| Problem::Changed(part))
    .collect();

    let (old, new) = (all_links(before.content), all_links(after.content));
    let targets = |all: &[(Fault, links::Link)]| -> Vec<String> {
        all.iter().map(|(_, link)| link.target.clone()).collect()
    };
    if targets(&old) != targets(&new) {
        out.push(Problem::TargetsChanged);
    }
    out.extend(same_words(&new, settled));

    if let Err(err) = after.content.validate() {
        out.push(Problem::Invalid(err.to_string()));
    }
    let known = faults(before.content);
    let is_repaired = |fault: &Fault| {
        settled
            .iter()
            .any(|one| one.fault == *fault && one.answer != Answer::NoFacts)
    };
    out.extend(
        faults(after.content)
            .into_iter()
            .filter(|fault| !known.contains(fault) || is_repaired(fault))
            .map(Problem::Faulty),
    );
    out
}

/// Whether taking each answer back at its own place turns `after` into
/// `before`. This does not use what [`apply`] did: it compares the two pages
/// with the answered places left out.
fn undo(before: &BlockDocument, after: &BlockDocument, settled: &[Settled]) -> bool {
    let mut restored = after.clone();
    let mut by_block: HashMap<&[usize], Vec<&Settled>> = HashMap::new();
    for one in links_from_the_back(settled) {
        by_block.entry(&one.fault.path).or_default().push(one);
    }
    for (path, answers) in by_block {
        let (Some(old), Some(new)) = (
            block_at(&before.blocks, path),
            block_at_mut(&mut restored.blocks, path),
        ) else {
            return false;
        };
        if !undo_block(old, new, &answers) {
            return false;
        }
    }
    restored == *before
}

fn undo_block(old: &Block, new: &mut Block, answers: &[&Settled]) -> bool {
    for one in answers {
        match one.answer {
            Answer::Level(_) => restore(old, new, "level"),
            Answer::Alt(_) => restore(old, new, "alt"),
            Answer::Decorative => restore(old, new, "decorative"),
            Answer::Layout => restore(old, new, "layout"),
            Answer::Header(_) => restore(old, new, "header"),
            Answer::FirstRow => {
                let header = new.attrs.get("header").cloned().unwrap_or(Value::Null);
                if let Some(rows) = new.attrs.get_mut("rows").and_then(Value::as_array_mut) {
                    rows.insert(0, header);
                }
                restore(old, new, "header");
            }
            Answer::LinkWords(_) | Answer::MoveLink(_) | Answer::NoFacts => {}
        }
    }
    // The table is back in its old shape, so its links have their old places.
    let (mut left, mut right) = (old.clone(), new.clone());
    let mut touched = false;
    for one in answers {
        let number = one.fault.link.unwrap_or(0);
        match one.answer {
            Answer::LinkWords(_) => {
                links::set_words(&mut left, number, "");
                links::set_words(&mut right, number, "");
            }
            Answer::MoveLink(_) => {
                if links::unwrap(&mut left, number) != links::unwrap(&mut right, number) {
                    return false;
                }
            }
            _ => continue,
        }
        touched = true;
    }
    if touched {
        if left != right {
            return false;
        }
        new.attrs = old.attrs.clone();
    }
    true
}

/// Gives `new` the value `old` has for `key`, or none if it has none.
fn restore(old: &Block, new: &mut Block, key: &str) {
    let Some(attrs) = new.attrs.as_object_mut() else {
        return;
    };
    match old.attrs.get(key) {
        Some(value) => attrs.insert(key.to_owned(), value.clone()),
        None => attrs.remove(key),
    };
}

/// Every link of a page, with its place as the fault it would be.
fn all_links(doc: &BlockDocument) -> Vec<(Fault, links::Link)> {
    let mut out = Vec::new();
    walk(doc, &mut |path, block| {
        for (number, link) in links::links(block).into_iter().enumerate() {
            let place = Fault {
                rule: Rule::VagueLink,
                path: path.to_vec(),
                link: Some(number),
            };
            out.push((place, link));
        }
    });
    out
}

/// Repaired links that share their words with a link to another place. Two
/// links the author wrote so are theirs.
fn same_words(all: &[(Fault, links::Link)], settled: &[Settled]) -> Vec<Problem> {
    let mut out = Vec::new();
    for (place, link) in all {
        let words = folded(&link.words);
        let is_repaired = settled.iter().any(|one| one.fault == *place);
        let clashes = all
            .iter()
            .any(|(_, other)| other.target != link.target && folded(&other.words) == words);
        let problem = Problem::SameWords(link.words.clone());
        if is_repaired && clashes && !out.contains(&problem) {
            out.push(problem);
        }
    }
    out
}

/// Where link `number` of the block is and where `words` are, once, between
/// the links before and after it.
fn place_for(
    block: &Block,
    number: usize,
    words: &str,
) -> Result<(links::Place, (usize, std::ops::Range<usize>)), Problem> {
    let all = links::links(block);
    let from = match all.get(number) {
        Some(link) => link.place.clone().ok_or(Problem::ButtonCannotMove)?,
        None => return Err(Problem::NoSuchFault),
    };
    let mut found = links::find(block, words);
    let to = match found.len() {
        0 => return Err(Problem::WordsNotFound(words.trim().to_owned())),
        1 => found.remove(0),
        _ => return Err(Problem::WordsNotUnique(words.trim().to_owned())),
    };
    let ahead = all
        .iter()
        .filter_map(|link| link.place.as_ref())
        .enumerate()
        .filter(|(index, _)| *index != number)
        .filter(|(_, place)| (place.field, place.open.start) < (to.0, to.1.start))
        .count();
    if ahead == number {
        Ok((from, to))
    } else {
        Err(Problem::LinksOutOfOrder)
    }
}

/// What is wrong with a text as such.
fn check_line(text: &str) -> Option<Problem> {
    if text.trim().is_empty() {
        Some(Problem::Blank)
    } else if text.trim().chars().any(char::is_control) {
        Some(Problem::NotOneLine)
    } else {
        None
    }
}

fn check_text(text: &str, known: &HashSet<String>) -> Vec<Problem> {
    let mut out: Vec<Problem> = check_line(text).into_iter().collect();
    if has_markup(text) {
        out.push(Problem::Markup);
    }
    out.extend(
        facts::facts(text)
            .into_iter()
            .filter(|fact| !known.contains(fact))
            .map(Problem::UnknownFact),
    );
    out
}

fn check_alt(block: &Block, alt: &str, sources: &Sources, known: &HashSet<String>) -> Vec<Problem> {
    let caption = block.attrs.get("caption").and_then(Value::as_str);
    let caption = plain(caption.unwrap_or(""));
    let captions = [caption.as_str(), sources.library_caption];
    if captions.iter().all(|c| c.trim().is_empty()) && file_words(sources.file_name).is_empty() {
        return vec![Problem::ImageWithoutFacts];
    }
    let mut out = check_text(alt, known);
    let chars = alt.trim().chars().count();
    if chars > MAX_ALT_CHARS {
        out.push(Problem::AltTooLong(chars));
    }
    let words = bare_words(alt);
    if words.is_empty() {
        return out;
    }
    if captions.iter().any(|c| bare_words(c) == words) {
        out.push(Problem::AltIsCaption);
    }
    if [sources.file_name, stem(sources.file_name)]
        .iter()
        .any(|name| bare_words(name) == words)
    {
        out.push(Problem::AltIsFileName);
    }
    out
}

fn check_first_row(block: &Block) -> Vec<Problem> {
    let rows = block.attrs.get("rows").and_then(Value::as_array);
    let first = rows
        .and_then(|rows| rows.first()?.as_array())
        .filter(|_| rows.is_some_and(|rows| rows.len() > 1));
    let Some(first) = first else {
        return vec![Problem::OnlyOneRow];
    };
    let names: Vec<String> = first
        .iter()
        .map(|cell| plain(cell.as_str().unwrap_or("")))
        .collect();
    check_header(&names, columns(block))
}

/// One name for each column, none of them empty or there twice.
fn check_header(names: &[String], columns: usize) -> Vec<Problem> {
    let mut out = Vec::new();
    if names.len() != columns {
        out.push(Problem::HeaderCount {
            names: names.len(),
            columns,
        });
    }
    let mut seen = HashSet::new();
    for (column, name) in names.iter().enumerate() {
        let folded = folded(name);
        if folded.is_empty() {
            out.push(Problem::HeaderBlank(column));
        } else if !seen.insert(folded) {
            out.push(Problem::HeaderTwice(name.trim().to_owned()));
        }
    }
    out
}

/// Cells in the widest row of a table.
fn columns(block: &Block) -> usize {
    let rows = block.attrs.get("rows").and_then(Value::as_array);
    rows.into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .map(Vec::len)
        .max()
        .unwrap_or(0)
}

/// An image that is shown, has no alternative text and is not marked.
fn lacks_alt(block: &Block) -> bool {
    let attr = |key| block.attrs.get(key).and_then(Value::as_str).unwrap_or("");
    matches!(block.kind, BlockKind::Image | BlockKind::MediaText)
        && (!attr("url").is_empty() || block.attrs.get("mediaId").is_some_and(Value::is_u64))
        && attr("alt").trim().is_empty()
        && !is_marked(block, "decorative")
}

/// A table with rows that names no column and is not marked.
fn lacks_header(block: &Block) -> bool {
    let header = block.attrs.get("header").and_then(Value::as_array);
    let is_named = header.into_iter().flatten().any(|cell| {
        cell.as_str()
            .is_some_and(|html| !plain(html).trim().is_empty())
    });
    block.kind == BlockKind::Table && columns(block) > 0 && !is_named && !is_marked(block, "layout")
}

fn is_marked(block: &Block, mark: &str) -> bool {
    block.attrs.get(mark) == Some(&Value::Bool(true))
}

fn level(block: &Block) -> u8 {
    let level = block.attrs.get("level").and_then(Value::as_u64);
    level.and_then(|l| u8::try_from(l).ok()).unwrap_or(2)
}

/// Text as the rules compare it: in lower case, with single spaces.
fn folded(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// Whether link words are vague even with other punctuation around them.
fn is_vague(words: &str) -> bool {
    VAGUE.contains(&bare_words(words).join(" ").as_str())
}

/// The words of a text without case and punctuation.
fn bare_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn stem(file_name: &str) -> &str {
    file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _)| stem)
}

/// The words of a file name that can say something about the picture: none
/// for a camera's or a generated name.
fn file_words(file_name: &str) -> Vec<String> {
    let stem = stem(file_name);
    let digits = stem.chars().filter(char::is_ascii_hexdigit).count();
    let others = stem
        .chars()
        .filter(|c| !c.is_ascii_hexdigit() && *c != '-' && *c != '_')
        .count();
    if digits >= 16 && others == 0 {
        return Vec::new();
    }
    let words = bare_words(stem);
    let says_something = words.iter().any(|word| {
        word.chars().all(char::is_alphabetic)
            && (!word.is_ascii() || word.len() > 2)
            && !EMPTY_NAMES.contains(&word.as_str())
    });
    if says_something {
        words
    } else {
        Vec::new()
    }
}

/// Calls `visit` for every block in reading order, with its path.
fn walk(doc: &BlockDocument, visit: &mut impl FnMut(&[usize], &Block)) {
    fn blocks(list: &[Block], path: &mut Vec<usize>, visit: &mut impl FnMut(&[usize], &Block)) {
        for (index, block) in list.iter().enumerate() {
            path.push(index);
            visit(path, block);
            if block.kind != BlockKind::Pattern {
                blocks(&block.children, path, visit);
            }
            path.pop();
        }
    }
    blocks(&doc.blocks, &mut Vec::new(), visit);
}

fn block_at<'a>(blocks: &'a [Block], path: &[usize]) -> Option<&'a Block> {
    let (first, rest) = path.split_first()?;
    let block = blocks.get(*first)?;
    if rest.is_empty() {
        Some(block)
    } else {
        block_at(&block.children, rest)
    }
}

fn block_at_mut<'a>(blocks: &'a mut [Block], path: &[usize]) -> Option<&'a mut Block> {
    let (first, rest) = path.split_first()?;
    let block = blocks.get_mut(*first)?;
    if rest.is_empty() {
        Some(block)
    } else {
        block_at_mut(&mut block.children, rest)
    }
}

#[cfg(test)]
mod tests;
