//! Checks on social and newsletter texts a model drafted from a post.
//!
//! One set of drafts holds a text for X, one for `LinkedIn`, the subject,
//! preview and summary of a newsletter, and the title and label of a social
//! card. Code checks here what it can see: the length of each text, that it
//! is plain text, that it links to the post and to nothing else, and that
//! every number, version and name in it stands in the post, its title, the
//! person's request or the site's own words.
//!
//! Code cannot see whether a draft tells the main point, or puts right words
//! in a wrong relation. The person who uses a draft is the check for that.

mod length;

use std::collections::HashSet;
use std::fmt;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

use crate::ai_text::{facts, text};
pub use length::x_length;
use length::{is_address, links, without_links};

/// Length of the text for X, as [`x_length`] counts it.
pub const X_LENGTH: RangeInclusive<usize> = 1..=280;
/// Words in the text for `LinkedIn`, links left out.
pub const LINKEDIN_WORDS: RangeInclusive<usize> = 50..=200;
/// Characters in a newsletter subject.
pub const SUBJECT_CHARS: RangeInclusive<usize> = 1..=60;
/// Characters in a newsletter preview.
pub const PREVIEW_CHARS: RangeInclusive<usize> = 40..=110;
/// Words in a newsletter summary, links left out.
pub const SUMMARY_WORDS: RangeInclusive<usize> = 40..=120;
/// Characters in a card title.
pub const CARD_TITLE_CHARS: RangeInclusive<usize> = 1..=60;
/// Characters in a card label.
pub const CARD_LABEL_CHARS: RangeInclusive<usize> = 1..=40;

/// One set of drafts for a post.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drafts {
    /// The text for X.
    pub x: String,
    /// The text for `LinkedIn`.
    pub linkedin: String,
    /// The newsletter texts.
    pub newsletter: Newsletter,
    /// The words on the social card.
    pub card: Card,
}

/// The newsletter texts of a set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Newsletter {
    /// The subject line.
    pub subject: String,
    /// The line a mail program shows after the subject.
    pub preview: String,
    /// The text of the mail.
    pub summary: String,
}

/// The words on the social card of a set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    /// The large line.
    pub title: String,
    /// The small line.
    pub label: String,
}

impl Drafts {
    /// The text of one part, without the space around it.
    #[must_use]
    pub fn text(&self, part: Part) -> &str {
        match part {
            Part::X => &self.x,
            Part::LinkedIn => &self.linkedin,
            Part::Subject => &self.newsletter.subject,
            Part::Preview => &self.newsletter.preview,
            Part::Summary => &self.newsletter.summary,
            Part::CardTitle => &self.card.title,
            Part::CardLabel => &self.card.label,
        }
        .trim()
    }

    /// Replaces the text of one part.
    pub fn set(&mut self, part: Part, text: &str) {
        let slot = match part {
            Part::X => &mut self.x,
            Part::LinkedIn => &mut self.linkedin,
            Part::Subject => &mut self.newsletter.subject,
            Part::Preview => &mut self.newsletter.preview,
            Part::Summary => &mut self.newsletter.summary,
            Part::CardTitle => &mut self.card.title,
            Part::CardLabel => &mut self.card.label,
        };
        text.trim().clone_into(slot);
    }
}

/// One text of a set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// The text for X.
    X,
    /// The text for `LinkedIn`.
    LinkedIn,
    /// The newsletter subject.
    Subject,
    /// The newsletter preview.
    Preview,
    /// The newsletter summary.
    Summary,
    /// The card title.
    CardTitle,
    /// The card label.
    CardLabel,
}

impl Part {
    /// Every part, in the order of the drafts.
    pub const ALL: [Self; 7] = [
        Self::X,
        Self::LinkedIn,
        Self::Subject,
        Self::Preview,
        Self::Summary,
        Self::CardTitle,
        Self::CardLabel,
    ];

    /// The text's place in [`Drafts`].
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::X => "x",
            Self::LinkedIn => "linkedin",
            Self::Subject => "newsletter.subject",
            Self::Preview => "newsletter.preview",
            Self::Summary => "newsletter.summary",
            Self::CardTitle => "card.title",
            Self::CardLabel => "card.label",
        }
    }

    /// Whether the text may have more than one line.
    const fn has_lines(self) -> bool {
        matches!(self, Self::X | Self::LinkedIn | Self::Summary)
    }

    /// How often the post's address stands in the text.
    const fn addresses(self) -> RangeInclusive<usize> {
        match self {
            Self::X | Self::LinkedIn => 1..=1,
            Self::Summary => 0..=1,
            _ => 0..=0,
        }
    }

    /// The allowed length and its unit.
    const fn bounds(self) -> (RangeInclusive<usize>, Unit) {
        match self {
            Self::X => (X_LENGTH, Unit::XCharacters),
            Self::LinkedIn => (LINKEDIN_WORDS, Unit::Words),
            Self::Subject => (SUBJECT_CHARS, Unit::Characters),
            Self::Preview => (PREVIEW_CHARS, Unit::Characters),
            Self::Summary => (SUMMARY_WORDS, Unit::Words),
            Self::CardTitle => (CARD_TITLE_CHARS, Unit::Characters),
            Self::CardLabel => (CARD_LABEL_CHARS, Unit::Characters),
        }
    }
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::X => "the X text",
            Self::LinkedIn => "the LinkedIn text",
            Self::Subject => "the newsletter subject",
            Self::Preview => "the newsletter preview",
            Self::Summary => "the newsletter summary",
            Self::CardTitle => "the card title",
            Self::CardLabel => "the card label",
        })
    }
}

/// What a length is counted in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// Characters.
    Characters,
    /// Characters as X counts them.
    XCharacters,
    /// Words, links left out.
    Words,
}

impl fmt::Display for Unit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Characters => "characters",
            Self::XCharacters => "characters (a link counts 23, an emoji 2)",
            Self::Words => "words without the link",
        })
    }
}

/// The rule a text breaks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    /// It is too short or too long.
    Length {
        /// Its length.
        found: usize,
        /// The allowed range.
        allowed: RangeInclusive<usize>,
        /// What both are counted in.
        unit: Unit,
    },
    /// It holds a line break it may not have, or a character no reader sees.
    Characters,
    /// It holds Markdown or HTML.
    Markup,
    /// It holds a hashtag or a mention.
    Tag(String),
    /// It links to something other than the post.
    OtherLink(String),
    /// The post's address is missing, or there too often.
    Address {
        /// How often it is there.
        found: usize,
        /// How often it may be there.
        allowed: RangeInclusive<usize>,
    },
    /// A number, version or name that is not in the post or the request.
    UnknownFact(String),
    /// The preview says the same as the subject.
    RepeatsSubject,
    /// A character that cannot be drawn on a card.
    CardCharacter(char),
}

/// A text of a set that breaks a rule. The message is written for the model,
/// which gets it back to try again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// Which text.
    pub part: Part,
    /// What is wrong with it.
    pub rule: Rule,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let part = self.part;
        match &self.rule {
            Rule::Length {
                found,
                allowed,
                unit,
            } => write!(
                f,
                "{part} has {found} {unit}, it needs {} to {}",
                allowed.start(),
                allowed.end()
            ),
            Rule::Characters if part.has_lines() => {
                write!(f, "{part} must not have control or hidden characters")
            }
            Rule::Characters => write!(f, "{part} must be one line without hidden characters"),
            Rule::Markup => write!(f, "{part} must be plain text without Markdown or HTML"),
            Rule::Tag(tag) => write!(f, "{part} must not have a hashtag or a mention: `{tag}`"),
            Rule::OtherLink(link) => write!(
                f,
                "{part} must link to nothing but the post's address: `{link}`"
            ),
            Rule::Address { found, allowed } => write!(
                f,
                "{part} has the post's address {found} times, it needs {}",
                match (allowed.start(), allowed.end()) {
                    (0, 0) => "none",
                    (0, _) => "one at most",
                    _ => "exactly one",
                }
            ),
            Rule::UnknownFact(fact) => write!(
                f,
                "`{fact}` in {part} is not in the post or the request; use only what they say, in their own form, and write headings like a sentence"
            ),
            Rule::RepeatsSubject => write!(f, "{part} must not repeat the subject"),
            Rule::CardCharacter(c) => write!(f, "{part} has `{c}`, which a card cannot show"),
        }
    }
}

impl std::error::Error for Problem {}

/// What a set of drafts is checked against.
#[derive(Clone, Copy, Debug)]
pub struct Source<'a> {
    /// The post's title.
    pub title: &'a str,
    /// The post's text, as a reader sees it.
    pub text: &'a str,
    /// The post's public address.
    pub address: &'a str,
    /// What the person asked for.
    pub request: &'a str,
    /// The site's own words: its name, description and style guide.
    pub site: &'a str,
}

/// Whether the checks can judge drafts for a post with this text. They count
/// words by the spaces between them, which some languages do not write.
#[must_use]
pub fn is_supported(text: &str) -> bool {
    !facts::is_unspaced(text)
}

/// Runs every check on a set and returns all problems, so the model can fix
/// them in one go. A part without a problem may be shown.
#[must_use]
pub fn check(source: Source<'_>, drafts: &Drafts) -> Vec<Problem> {
    let known = Known::of(source);
    let mut problems = Vec::new();
    for part in Part::ALL {
        let text = drafts.text(part);
        let mut rules = Vec::new();
        check_length(part, text, &mut rules);
        check_plain(part, text, &mut rules);
        check_links(part, text, source.address, &known, &mut rules);
        rules.extend(known.missing(text).into_iter().map(Rule::UnknownFact));
        if part == Part::Preview && same_words(text, drafts.text(Part::Subject)) {
            rules.push(Rule::RepeatsSubject);
        }
        if matches!(part, Part::CardTitle | Part::CardLabel) {
            let unknown = text.chars().find(|c| !on_card(*c) && !c.is_control());
            rules.extend(unknown.map(Rule::CardCharacter));
        }
        problems.extend(rules.into_iter().map(|rule| Problem { part, rule }));
    }
    problems
}

fn check_length(part: Part, text: &str, rules: &mut Vec<Rule>) {
    let (allowed, unit) = part.bounds();
    let found = match unit {
        Unit::Characters => text.chars().count(),
        Unit::XCharacters => x_length(text),
        Unit::Words => without_links(text).split_whitespace().count(),
    };
    if !allowed.contains(&found) {
        rules.push(Rule::Length {
            found,
            allowed,
            unit,
        });
    }
}

fn check_plain(part: Part, text: &str, rules: &mut Vec<Rule>) {
    let bad = |c: char| (c.is_control() && !(c == '\n' && part.has_lines())) || is_hidden(c);
    if text.contains(bad) {
        rules.push(Rule::Characters);
    }
    let words = without_links(text);
    if has_markup(&words) {
        rules.push(Rule::Markup);
    }
    rules.extend(tag(&words).map(Rule::Tag));
}

/// Characters that change the order of a text or carry one no reader sees.
fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{e0000}'..='\u{e007f}'
    )
}

fn has_markup(text: &str) -> bool {
    let heading = |line: &str| {
        let line = line.trim_start();
        let rest = line.trim_start_matches('#');
        rest.len() < line.len() && rest.starts_with(' ')
    };
    let tag = |(at, _): (usize, &str)| {
        text[at + 1..].starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!'))
    };
    ["**", "__", "](", "`"].iter().any(|m| text.contains(m))
        || text.lines().any(heading)
        || text.match_indices('<').any(tag)
}

/// The first hashtag or mention in `text`. `C#` and `#1` are neither.
fn tag(text: &str) -> Option<String> {
    let mut before = ' ';
    for (at, c) in text.char_indices() {
        let name: String = text[at + c.len_utf8()..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let found = match c {
            '#' | '\u{ff03}' => {
                !before.is_alphanumeric() && name.contains(|c: char| !c.is_numeric())
            }
            '@' | '\u{ff20}' => !name.is_empty(),
            _ => false,
        };
        if found {
            return Some(format!("{c}{name}"));
        }
        before = c;
    }
    None
}

fn check_links(part: Part, text: &str, address: &str, known: &Known, rules: &mut Vec<Rule>) {
    let mut found = 0;
    for link in links(text) {
        let link = &text[link];
        if is_address(link, address) {
            found += 1;
        } else {
            rules.push(Rule::OtherLink(link.to_owned()));
        }
    }
    let allowed = part.addresses();
    if !allowed.contains(&found) {
        rules.push(Rule::Address { found, allowed });
    }
    // A mail program or a network makes a link of `example.com` too. One the
    // post names itself, such as `Node.js`, stays.
    let words = without_links(text);
    let bare = words
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '-')))
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| is_domain(word) && !known.has(word));
    rules.extend(bare.map(|word| Rule::OtherLink(word.to_owned())));
}

fn is_domain(word: &str) -> bool {
    word.rsplit_once('.').is_some_and(|(host, last)| {
        !host.is_empty() && last.len() >= 2 && last.chars().all(|c| c.is_ascii_lowercase())
    })
}

/// Whether two texts are the same words, whatever their case and marks.
fn same_words(a: &str, b: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    words(a) == words(b)
}

/// Letters, digits and the marks a card has. Whether its font has the
/// letters is for the card itself to say.
fn on_card(c: char) -> bool {
    c.is_alphanumeric()
        || c == ' '
        || c.is_ascii_graphic()
        || matches!(
            c,
            '\u{2013}'
                | '\u{2014}'
                | '\u{2018}'
                | '\u{2019}'
                | '\u{201c}'
                | '\u{201d}'
                | '\u{2026}'
                | '\u{b7}'
                | '\u{d7}'
                | '\u{20ac}'
                | '\u{a3}'
        )
}

/// Numbers above ten in words. They are facts like `12` is.
const SPELLED: &[&str] = &[
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
    "thirty",
    "forty",
    "fifty",
    "sixty",
    "seventy",
    "eighty",
    "ninety",
    "dozen",
    "hundred",
    "thousand",
    "million",
    "billion",
    "trillion",
];

/// The words a draft may take its facts from, in lower case.
struct Known(HashSet<String>);

impl Known {
    fn of(source: Source<'_>) -> Self {
        let texts = [source.title, source.text, source.request, source.site];
        let words = texts.into_iter().flat_map(facts::words);
        Self(words.map(|word| word.to_lowercase()).collect())
    }

    /// Whether `word` is known, in any case, as one or as many.
    fn has(&self, word: &str) -> bool {
        let word = word.to_lowercase();
        self.0.contains(&word)
            || self.0.contains(&format!("{word}s"))
            || word.strip_suffix('s').is_some_and(|w| self.0.contains(w))
    }

    /// The facts of `text` that are not known. A line starts a sentence, and
    /// the number that counts a line is no fact.
    fn missing(&self, text: &str) -> Vec<String> {
        let mut missing = Vec::new();
        for line in without_links(text).lines() {
            let line = without_counter(line);
            let mut spelled: Vec<String> = facts::words(line)
                .into_iter()
                .filter(|word| SPELLED.contains(&word.to_lowercase().as_str()))
                .collect();
            spelled.sort_unstable();
            for fact in facts::facts(line).into_iter().chain(spelled) {
                // A bare domain is reported as a link.
                if !self.has(&fact) && !is_domain(&fact) && !missing.contains(&fact) {
                    missing.push(fact);
                }
            }
        }
        missing
    }
}

/// A line without the `1.`, `2)` or keycap it starts with.
fn without_counter(line: &str) -> &str {
    let line = line.trim_start();
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    if !(1..=2).contains(&(line.len() - rest.len())) {
        return line;
    }
    let keycap = rest.trim_start_matches('\u{fe0f}').strip_prefix('\u{20e3}');
    let counter = rest
        .strip_prefix(['.', ')'])
        .filter(|rest| rest.starts_with(' '));
    keycap.or(counter).unwrap_or(line)
}

/// A post's blocks as the text its drafts are made from and checked against.
#[must_use]
pub fn readable(content: &crate::block::BlockDocument) -> String {
    content.blocks.iter().map(text::block_text).collect()
}

#[cfg(test)]
mod tests;
