//! Finds the values in one piece of text and judges each against the sheet.

use chrono::NaiveDate;

use super::{Fact, FactKind};

/// The entries of the sheet as they stand today.
pub(super) struct Sheet<'a> {
    /// In force, and so able to show that a value is old.
    pub(super) active: &'a [&'a Fact],
    /// Start later: their values are known, but not yet to be written.
    pub(super) later: &'a [&'a Fact],
}

/// What one value in the text led to.
pub(super) enum Found {
    Edit {
        find: String,
        replace: String,
        fact: String,
    },
    Check {
        words: String,
    },
}

/// Words that make a sentence tell of the past.
const HISTORY: [&str; 14] = [
    "added",
    "began",
    "since",
    "introduced",
    "was",
    "were",
    "used to",
    "previously",
    "formerly",
    "until",
    "back in",
    "originally",
    "replaced",
    "renamed",
];

/// Units after a number that show it is a measure and not a version.
const UNITS: [&str; 16] = [
    "times", "x", "km", "m", "cm", "mm", "kg", "g", "l", "kb", "mb", "gb", "hours", "hour",
    "metres", "miles",
];

/// Words that make a sentence tell of what is to come.
const FUTURE: [&str; 5] = ["will", "soon", "upcoming", "next year", "from next"];

/// Words after a value that make it an amount and not the value itself.
const COMPARE: [&str; 5] = ["less", "more", "off", "cheaper", "extra"];

/// How many characters on each side of a name are read for an address.
const NEAR: usize = 256;

/// How often a value is widened by one word, at most.
const WIDEN: usize = 12;

/// How many places of one text are edited, and how many values of one sentence
/// are judged, at most; more are listed.
const EDITS: usize = 20;

const CURRENCY_SIGNS: [char; 3] = ['€', '$', '£'];
const CURRENCY_WORDS: [&str; 7] = ["euros", "euro", "eur", "usd", "dollars", "gbp", "pounds"];
const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

pub(super) fn is_history_heading(text: &str) -> bool {
    let text = mask_tags(text).to_lowercase();
    text.trim() == "history"
        || [
            "changelog",
            "change log",
            "release history",
            "release notes",
            "version history",
        ]
        .iter()
        .any(|cue| has_word(&text, cue))
}

/// The byte ranges of the tags in `text`, in order.
fn tags(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut open = None;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '<'
            && chars
                .peek()
                .is_some_and(|&(_, n)| n.is_ascii_alphabetic() || n == '/')
        {
            open.get_or_insert(i);
        }
        if c == '>' {
            out.extend(open.take().map(|start| (start, i + 1)));
        }
    }
    // A tag that never closes runs to the end.
    out.extend(open.map(|start| (start, text.len())));
    out
}

/// The text with every byte of a tag turned into a space, so that addresses
/// and attribute values are not read, and byte positions stay the same.
fn mask_tags(text: &str) -> String {
    let mut out = text.to_owned();
    for (start, end) in tags(text) {
        out.replace_range(start..end, &" ".repeat(end - start));
    }
    out
}

/// The text as a reader sees its words run: without the tags, except that a
/// line break stays a space.
struct Seen {
    text: String,
    /// Where each tag ends in the source, and by how many bytes the source is
    /// ahead of `text` from there on.
    ahead: Vec<(usize, usize)>,
}

impl Seen {
    fn new(source: &str, tags: &[(usize, usize)]) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut ahead = Vec::with_capacity(tags.len());
        let (mut done, mut dropped) = (0, 0);
        for &(start, end) in tags {
            text.push_str(&source[done..start]);
            let breaks = source[start..end]
                .strip_prefix("<br")
                .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric));
            if breaks {
                text.push(' ');
            }
            dropped += end - start - usize::from(breaks);
            ahead.push((end, dropped));
            done = end;
        }
        text.push_str(&source[done..]);
        Self { text, ahead }
    }

    /// Where a span of the source that holds no tag stands in `text`.
    fn span(&self, span: (usize, usize)) -> (usize, usize) {
        let before = self.ahead.partition_point(|&(end, _)| end <= span.0);
        let dropped = before.checked_sub(1).map_or(0, |i| self.ahead[i].1);
        (span.0 - dropped, span.1 - dropped)
    }
}

/// Turns every byte of the ranges from `open` to `close` into a space.
fn blank(text: &mut String, open: &str, close: &str) {
    let mut at = 0;
    while let Some(start) = text[at..].find(open).map(|i| at + i) {
        let inner = start + open.len();
        let Some(end) = text[inner..].find(close).map(|i| inner + i + close.len()) else {
            return;
        };
        text.replace_range(start..end, &" ".repeat(end - start));
        at = end;
    }
}

/// The text as renames and as values are read: without tags and quotations,
/// and for values also without inline code.
fn readable(text: &str) -> (String, String) {
    let mut quoted = text.to_owned();
    blank(&mut quoted, "<q>", "</q>");
    let mut plain = mask_tags(&quoted);
    for (open, close) in [("\"", "\""), ("“", "”"), ("«", "»")] {
        blank(&mut plain, open, close);
    }
    let mut spoken = text.to_owned();
    blank(&mut spoken, "<code", "</code>");
    let spoken = plain
        .char_indices()
        .map(|(i, c)| {
            if spoken.as_bytes()[i] == b' ' {
                " ".repeat(c.len_utf8())
            } else {
                c.to_string()
            }
        })
        .collect();
    (plain, spoken)
}

/// Byte positions where `word` stands as a whole word in `text`.
fn word_positions<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word)
        .map(|(at, _)| at)
        .filter(move |&at| {
            !word.is_empty()
                && !text[..at]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric)
                && !text[at + word.len()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_alphanumeric)
        })
}

fn has_word(text: &str, word: &str) -> bool {
    word_positions(text, word).next().is_some()
}

/// Byte ranges of the sentences of `text`.
fn sentences(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let ends = c == '\n'
            || (matches!(c, '.' | '!' | '?')
                && chars.peek().is_none_or(|(_, n)| n.is_whitespace()));
        if ends {
            out.push((start, at + c.len_utf8()));
            start = at + c.len_utf8();
        }
    }
    if start < text.len() {
        out.push((start, text.len()));
    }
    out
}

/// A value found in a sentence: the whole of it, and the part that an edit changes.
struct Value {
    kind: FactKind,
    start: usize,
    end: usize,
    /// The number of a version or price; the whole of a date.
    part: (usize, usize),
    /// A version that says it is one (`v2.4`, `version 2.4`).
    marked: bool,
}

/// Runs of digits, with dots or commas between digits.
fn numbers(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len()
            && (bytes[at].is_ascii_digit()
                || (matches!(bytes[at], b'.' | b',')
                    && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)))
        {
            at += 1;
        }
        out.push((start, at));
    }
    out
}

fn next_word(text: &str) -> &str {
    let rest = text.trim_start();
    let end = rest
        .find(|c: char| !c.is_alphabetic())
        .unwrap_or(rest.len());
    &rest[..end]
}

fn last_word(text: &str) -> &str {
    let rest = text.trim_end();
    let start = rest
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphabetic())
        .last()
        .map_or(rest.len(), |(i, _)| i);
    &rest[start..]
}

/// Dates as `2026-03-01`, `1 March 2026` or `March 1, 2026`.
fn dates(lower: &str) -> Vec<(usize, usize, NaiveDate)> {
    let mut out = Vec::new();
    for (start, end) in numbers(lower) {
        if let Some(candidate) = lower.get(start..start + 10) {
            if let Ok(day) = NaiveDate::parse_from_str(candidate, "%Y-%m-%d") {
                out.push((start, start + 10, day));
                continue;
            }
        }
        let Ok(number) = lower[start..end].parse::<u32>() else {
            continue;
        };
        for (month, name) in MONTHS.iter().enumerate() {
            let month = u32::try_from(month + 1).unwrap_or_default();
            // `1 March 2026`
            if let Some(rest) = lower[end..]
                .strip_prefix(' ')
                .and_then(|r| r.strip_prefix(name))
            {
                if let Some((year, len)) = year_after(rest) {
                    if let Some(day) = NaiveDate::from_ymd_opt(year, month, number) {
                        out.push((start, end + 1 + name.len() + len, day));
                    }
                }
            }
            // `March 1, 2026`
            let before = lower[..start]
                .strip_suffix(' ')
                .filter(|b| b.ends_with(name));
            if let (Some(before), Some((year, len))) = (before, year_after(&lower[end..])) {
                if let Some(day) = NaiveDate::from_ymd_opt(year, month, number) {
                    out.push((before.len() - name.len(), end + len, day));
                }
            }
        }
    }
    out
}

/// A four-digit year after an optional comma, and the bytes it takes.
fn year_after(rest: &str) -> Option<(i32, usize)> {
    let trimmed = rest.strip_prefix(',').unwrap_or(rest);
    let trimmed = trimmed.strip_prefix(' ')?;
    let digits = trimmed.get(..4)?;
    let year = digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits.parse().ok())??;
    Some((year, rest.len() - trimmed.len() + 4))
}

/// The versions, prices and dates of `text`.
fn values(text: &str) -> Vec<Value> {
    let lower = text.to_ascii_lowercase();
    let dates = dates(&lower);
    let mut out: Vec<Value> = dates
        .iter()
        .map(|&(start, end, _)| Value {
            kind: FactKind::Date,
            start,
            end,
            part: (start, end),
            marked: false,
        })
        .collect();
    let mut spans: Vec<(usize, usize)> = dates.iter().map(|&(s, e, _)| (s, e)).collect();
    spans.sort_unstable();
    let mut spans = spans.into_iter().peekable();
    let mut covered = 0;
    for (from, to) in numbers(&lower) {
        while let Some((_, end)) = spans.next_if(|&(start, _)| start <= from) {
            covered = covered.max(end);
        }
        if from < covered {
            continue;
        }
        let part = (from, to);
        let before = &lower[..from];
        let after = &lower[to..];
        let sign = before
            .chars()
            .next_back()
            .filter(|c| CURRENCY_SIGNS.contains(c));
        let price = if let Some(sign) = sign {
            Some((from - sign.len_utf8(), to))
        } else if let Some(sign) = after.chars().next().filter(|c| CURRENCY_SIGNS.contains(c)) {
            Some((from, to + sign.len_utf8()))
        } else {
            let word = next_word(after);
            CURRENCY_WORDS.contains(&word).then(|| {
                (
                    from,
                    to + after.len() - after.trim_start().len() + word.len(),
                )
            })
        };
        if let Some((start, end)) = price {
            out.push(Value {
                kind: FactKind::Price,
                start,
                end,
                part,
                marked: false,
            });
            continue;
        }
        let v_prefix = before.ends_with('v')
            && !before[..before.len() - 1]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
        let marked = v_prefix || matches!(last_word(before), "version" | "release");
        // A letter against the digits (`h2`, `mp4`) is part of a name.
        if !v_prefix
            && before
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let measure = UNITS.contains(&next_word(after)) || after.starts_with('%');
        if measure || !(marked || lower[from..to].contains('.')) {
            continue;
        }
        let start = if v_prefix { from - 1 } else { from };
        out.push(Value {
            kind: FactKind::Version,
            start,
            end: to,
            part,
            marked,
        });
    }
    out.sort_by_key(|v| v.start);
    // A sign or a number belongs to one value only: the first one keeps it.
    let mut end = 0;
    out.retain(|v| {
        let alone = v.start >= end;
        if alone {
            end = v.end;
        }
        alone
    });
    out
}

/// The number of a value written as `current`, for a version or a price.
fn number_of(current: &str) -> Option<&str> {
    numbers(current).first().map(|&(s, e)| &current[s..e])
}

fn day_of(written: &str) -> Option<NaiveDate> {
    dates(&written.to_ascii_lowercase()).first().map(|d| d.2)
}

fn currency(written: &str) -> Option<&'static str> {
    let lower = written.to_ascii_lowercase();
    [
        ("eur", ["€", "eur"]),
        ("usd", ["$", "usd"]),
        ("usd", ["dollar", "usd"]),
        ("gbp", ["£", "gbp"]),
        ("gbp", ["pound", "gbp"]),
    ]
    .into_iter()
    .find(|(_, marks)| marks.iter().any(|m| lower.contains(m)))
    .map(|(code, _)| code)
}

/// Whether `value`, written in `text`, is what the entry calls current.
fn is_current(fact: &Fact, value: &Value, text: &str) -> bool {
    let written = &text[value.start..value.end];
    match value.kind {
        FactKind::Date => day_of(&fact.current) == day_of(written),
        kind => {
            number_of(&fact.current) == Some(&text[value.part.0..value.part.1])
                && (kind != FactKind::Price || currency(&fact.current) == currency(written))
        }
    }
}

fn components(number: &str) -> Option<Vec<u64>> {
    number.split(['.', ',']).map(|n| n.parse().ok()).collect()
}

/// What to write over which part of `value`, when the entry shows it to be old.
fn newer<'f>(fact: &'f Fact, value: &Value, text: &str) -> Option<&'f str> {
    let written = &text[value.start..value.end];
    match value.kind {
        FactKind::Date => {
            let lower = fact.current.to_ascii_lowercase();
            let &(start, end, day) = dates(&lower).first()?;
            (day_of(written)? < day).then(|| &fact.current[start..end])
        }
        FactKind::Price => {
            (currency(written) == currency(&fact.current)).then(|| number_of(&fact.current))?
        }
        _ => {
            let new = number_of(&fact.current)?;
            let old = components(&text[value.part.0..value.part.1])?;
            let now = components(new)?;
            // `2` stands for every `2.x`.
            (old < now && !now.starts_with(&old)).then_some(new)
        }
    }
}

fn words_of(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect()
}

fn is_article(word: &str) -> bool {
    matches!(word, "the" | "a" | "an" | "of" | "for")
}

/// The words of a subject, in lower case.
fn subject_words(subject: &str) -> Vec<String> {
    words_of(&subject.to_lowercase())
        .into_iter()
        .filter(|w| !is_article(w))
        .map(str::to_owned)
        .collect()
}

/// Words that say an entry holds the newest version of what it names.
const NEWEST: [&str; 3] = ["newest", "latest", "current"];

/// The words that name what an entry is about. A version entry may describe
/// its name after a comma or colon (`Lumen Server, the app: newest version`):
/// then a name of two words or more stands alone.
fn name_words(fact: &Fact) -> Vec<String> {
    if fact.kind == FactKind::Version {
        if let Some((name, rest)) = fact.subject.split_once([',', ':']) {
            let rest = rest.to_lowercase();
            let name = subject_words(name);
            if name.len() > 1 && NEWEST.iter().any(|cue| has_word(&rest, cue)) {
                return name;
            }
        }
    }
    subject_words(&fact.subject)
}

/// Whether the last words of `before` are the subject, in its order.
fn ends_with_subject(before: &[&str], subject: &[String]) -> bool {
    let mut rest = before.iter().rev();
    subject.iter().rev().enumerate().all(|(i, word)| {
        rest.by_ref()
            .find(|w| i == 0 || !is_article(w))
            .is_some_and(|w| w == word)
    })
}

/// Whether the subject stands right before the value, with at most the words
/// between that only join the two.
fn beside(subject: &[String], before: &str, value: &Value) -> bool {
    let joining: &[&str] = match value.kind {
        FactKind::Price => &[
            "costs", "cost", "is", "now", "at", "for", "price", "priced", "just", "only",
        ],
        FactKind::Date => &["on", "is", "from", "at", "now"],
        _ if value.marked => &["version", "release", "is", "at", "now"],
        // A bare `2.4` belongs to the name it directly follows, or to nothing.
        _ => &[],
    };
    let mut words = words_of(before);
    loop {
        if ends_with_subject(&words, subject) {
            return true;
        }
        if !words.pop().is_some_and(|w| joining.contains(&w)) {
            return false;
        }
    }
}

/// A place to change, before its words are made unique.
struct Hit<'f> {
    at: (usize, usize),
    part: (usize, usize),
    new: &'f str,
    fact: &'f Fact,
}

/// What was read in one text, in the order it was met.
#[derive(Default)]
struct Read<'f> {
    hits: Vec<Hit<'f>>,
    checks: Vec<(usize, String)>,
}

/// `text[start..end]`, widened by whole words until it occurs once in `text`.
fn unique_span(text: &str, mut start: usize, mut end: usize) -> Option<(usize, usize)> {
    let once = |s: usize, e: usize| {
        let needle = &text[s..e];
        let step = needle.chars().next().map_or(1, char::len_utf8);
        text.find(needle)
            .is_some_and(|first| !text[first + step..].contains(needle))
    };
    for _ in 0..WIDEN {
        if once(start, end) {
            break;
        }
        if start > 0 {
            let head = text[..start].trim_end();
            start = head.rfind(char::is_whitespace).map_or(0, |i| {
                i + head[i..].chars().next().map_or(1, char::len_utf8)
            });
        } else {
            let tail = &text[end..];
            let skipped = tail.len() - tail.trim_start().len();
            let rest = &tail[skipped..];
            end += skipped + rest.find(char::is_whitespace).unwrap_or(rest.len());
        }
    }
    once(start, end).then_some((start, end))
}

/// Edits and checks of one text, in reading order. Places whose words run into
/// each other become one edit.
fn settle(text: &str, mut read: Read<'_>) -> Vec<Found> {
    read.hits.sort_by_key(|h| h.at.0);
    let mut groups: Vec<((usize, usize), Vec<Hit<'_>>)> = Vec::new();
    let mut out: Vec<(usize, Found)> = Vec::new();
    for (i, hit) in read.hits.into_iter().enumerate() {
        let span = if i < EDITS {
            unique_span(text, hit.at.0, hit.at.1)
        } else {
            None
        };
        let Some(span) = span else {
            let words = text[hit.at.0..hit.at.1].to_owned();
            out.push((hit.at.0, Found::Check { words }));
            continue;
        };
        match groups.last_mut() {
            Some((open, hits)) if span.0 < open.1 => {
                *open = (open.0.min(span.0), open.1.max(span.1));
                hits.push(hit);
            }
            _ => groups.push((span, vec![hit])),
        }
    }
    for ((start, end), hits) in groups {
        let id = &hits[0].fact.id;
        // Two entries, or two changes of the same bytes: left to a person.
        if hits.iter().any(|h| &h.fact.id != id)
            || hits.windows(2).any(|w| w[1].part.0 < w[0].part.1)
        {
            let words = text[start..end].to_owned();
            out.push((start, Found::Check { words }));
            continue;
        }
        let mut replace = String::new();
        let mut done = start;
        for hit in &hits {
            replace.push_str(&text[done..hit.part.0]);
            replace.push_str(hit.new);
            done = hit.part.1;
        }
        replace.push_str(&text[done..end]);
        out.push((
            start,
            Found::Edit {
                find: text[start..end].to_owned(),
                replace,
                fact: id.clone(),
            },
        ));
    }
    out.extend(
        read.checks
            .into_iter()
            .map(|(at, words)| (at, Found::Check { words })),
    );
    out.sort_by_key(|f| f.0);
    out.into_iter().map(|f| f.1).collect()
}

/// Whether the name at `span` is part of an address or of a longer name.
fn within_name(text: &str, span: (usize, usize)) -> bool {
    let joins = |c: char| matches!(c, '-' | '_');
    let head = &text[..span.0];
    let tail = &text[span.1..];
    // Only so far to each side: a text without spaces would be read over and over.
    let start = head
        .char_indices()
        .rev()
        .take(NEAR)
        .take_while(|(_, c)| !c.is_whitespace())
        .last()
        .map_or(span.0, |(i, _)| i);
    let end = tail
        .char_indices()
        .take(NEAR)
        .take_while(|(_, c)| !c.is_whitespace())
        .last()
        .map_or(span.1, |(i, c)| span.1 + i + c.len_utf8());
    let token = &text[start..end];
    let ending = tail
        .strip_prefix('.')
        .is_some_and(|rest| rest.starts_with(char::is_alphabetic));
    ending
        || head.ends_with(char::is_alphanumeric)
        || tail.starts_with(char::is_alphanumeric)
        || head.ends_with(joins)
        || tail.starts_with(joins)
        || ["/", "@", "www."].iter().any(|mark| token.contains(mark))
}

/// Whether a sentence in lower case tells of the new name too, or of what is to
/// come: then it may be about the renaming itself.
fn tells_of_renaming(sentence: &str, former: &str, current: &str) -> bool {
    let former = former.to_lowercase();
    let current = current.to_lowercase();
    let mut old = word_positions(sentence, &former).peekable();
    let mut last_old = None;
    // The new name may stand inside the old one, which says nothing.
    let new_apart = word_positions(sentence, &current).any(|at| {
        while let Some(start) = old.next_if(|&start| start <= at) {
            last_old = Some(start);
        }
        last_old.is_none_or(|start| at + current.len() > start + former.len())
    });
    new_apart || FUTURE.iter().any(|cue| has_word(sentence, cue))
}

pub(super) fn scan(text: &str, context: Option<&str>, code: bool, sheet: &Sheet<'_>) -> Vec<Found> {
    let (named, spoken) = if code {
        (text.to_owned(), String::new())
    } else {
        readable(text)
    };
    let context = context.map(|c| mask_tags(c).to_lowercase());
    let mut read = Read::default();
    // In code a `<` is what it says, not a tag.
    let seen = Seen::new(text, &if code { Vec::new() } else { tags(text) });
    // Code is one piece: it has no sentences and no past.
    let pieces = if code {
        vec![(0, text.len())]
    } else {
        sentences(&mask_tags(text))
    };
    for (from, to) in pieces {
        let lower = named[from..to].to_lowercase();
        if !code && HISTORY.iter().any(|cue| has_word(&lower, cue)) {
            continue;
        }
        for fact in sheet.active.iter().filter(|f| f.kind == FactKind::Rename) {
            let Some(former) = fact.former.as_deref() else {
                continue;
            };
            // A name without a letter or digit would match the blanked places.
            if !former.chars().any(char::is_alphanumeric)
                || (!code && tells_of_renaming(&lower, former, &fact.current))
            {
                continue;
            }
            for at in word_positions(&named[from..to], former) {
                let span = (from + at, from + at + former.len());
                // A former name with a space in it can match blanked bytes: a
                // tag or a quotation that an edit would cut into.
                if text.as_bytes()[span.0..span.1] != named.as_bytes()[span.0..span.1] {
                    continue;
                }
                // The new name may hold the old one.
                let window = span.0.saturating_sub(fact.current.len())
                    ..(span.1 + fact.current.len()).min(named.len());
                let renamed = named.as_bytes()[window.clone()]
                    .windows(fact.current.len().max(1))
                    .enumerate()
                    .any(|(i, w)| {
                        w == fact.current.as_bytes()
                            && window.start + i <= span.0
                            && window.start + i + w.len() >= span.1
                    });
                // A tag neither parts a name from what touches it nor lends
                // it the slash of an address.
                if !renamed && !within_name(&seen.text, seen.span(span)) {
                    read.hits.push(Hit {
                        at: span,
                        part: span,
                        new: &fact.current,
                        fact,
                    });
                }
            }
        }
        // A command pins what it pins; only a new name changes code.
        if code {
            continue;
        }
        let words = &spoken[from..to];
        let values = values(words);
        let mut rest = String::new();
        let mut done = 0;
        for value in &values {
            rest.push_str(&words[done..value.start]);
            rest.push(' ');
            done = value.end;
        }
        rest.push_str(&words[done..]);
        let place = Sentence {
            from,
            words,
            lower: words.to_lowercase(),
            // A cell that is only a value is named by its column and row.
            cell: context
                .as_deref()
                .filter(|_| !rest.chars().any(char::is_alphabetic)),
            values,
        };
        for (i, value) in place.values.iter().enumerate() {
            if i < EDITS {
                judge(&place, value, sheet, &mut read);
            } else if !is_known(value, place.words, sheet) {
                read.list(&place, value);
            }
        }
    }
    settle(text, read)
}

/// One sentence of a text and the values read in it.
struct Sentence<'a> {
    /// Where the sentence starts in the text.
    from: usize,
    words: &'a str,
    /// The words in lower case.
    lower: String,
    /// What names the values, when the sentence itself has no words.
    cell: Option<&'a str>,
    values: Vec<Value>,
}

impl Read<'_> {
    fn list(&mut self, place: &Sentence<'_>, value: &Value) {
        let words = place.words[value.start..value.end].to_owned();
        self.checks.push((place.from + value.start, words));
    }
}

/// Whether the value is some entry's current one.
fn is_known(value: &Value, text: &str, sheet: &Sheet<'_>) -> bool {
    sheet
        .active
        .iter()
        .chain(sheet.later)
        .any(|f| f.kind == value.kind && is_current(f, value, text))
}

fn judge<'f>(place: &Sentence<'_>, value: &Value, sheet: &Sheet<'f>, read: &mut Read<'f>) {
    let of_kind = |facts: &'f [&'f Fact]| facts.iter().copied().filter(|f| f.kind == value.kind);
    // Nothing to do.
    if is_known(value, place.words, sheet) {
        return;
    }
    let about = place.cell.unwrap_or(&place.lower);
    let before = place.words[..value.start].to_lowercase();
    let mut named = false;
    let mut sure: Vec<(usize, &Fact)> = Vec::new();
    for fact in of_kind(sheet.active) {
        let subject = name_words(fact);
        if subject.is_empty() || !subject.iter().all(|w| has_word(about, w)) {
            continue;
        }
        named = true;
        if place.cell.is_some() || beside(&subject, &before, value) {
            sure.push((subject.len(), fact));
        }
    }
    let best = sure.iter().map(|m| m.0).max();
    sure.retain(|m| Some(m.0) == best);

    let alone = place.values.iter().filter(|v| v.kind == value.kind).count() == 1;
    let unsure = FUTURE.iter().any(|cue| has_word(&place.lower, cue))
        || COMPARE.contains(&next_word(&place.words[value.end..]).to_lowercase().as_str());
    if let [(_, fact)] = sure.as_slice() {
        if alone && !unsure {
            if let Some(new) = newer(fact, value, place.words) {
                let span = |(s, e): (usize, usize)| (place.from + s, place.from + e);
                read.hits.push(Hit {
                    at: span((value.start, value.end)),
                    part: span(value.part),
                    new,
                    fact,
                });
                return;
            }
        }
    }
    let list = match value.kind {
        // Past dates without an entry belong to the site audit.
        FactKind::Date => !sure.is_empty(),
        FactKind::Price => true,
        // A bare `2.4` that no entry speaks of may be any number.
        _ => value.marked || named,
    };
    if list {
        read.list(place, value);
    }
}
