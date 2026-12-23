//! Finds the values in one piece of text and judges each against the sheet.

use chrono::NaiveDate;

use super::{Fact, FactKind};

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
const HISTORY: [&str; 12] = [
    "added",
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
];

/// Units after a number that show it is a measure and not a version.
const UNITS: [&str; 14] = [
    "km", "m", "cm", "mm", "kg", "g", "l", "kb", "mb", "gb", "hours", "hour", "metres", "miles",
];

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
    [
        "changelog",
        "change log",
        "release history",
        "release notes",
        "version history",
        "history",
    ]
    .iter()
    .any(|cue| has_word(&text, cue))
}

/// The text with every byte of a tag turned into a space, so that addresses
/// and attribute values are not read, and byte positions stay the same.
fn mask_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<'
            && chars
                .peek()
                .is_some_and(|n| n.is_ascii_alphabetic() || *n == '/')
        {
            in_tag = true;
        }
        if in_tag {
            out.extend(std::iter::repeat_n(' ', c.len_utf8()));
            in_tag = c != '>';
        } else {
            out.push(c);
        }
    }
    out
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
    for (from, to) in numbers(&lower) {
        if dates.iter().any(|&(s, e, _)| from >= s && from < e) {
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
    out
}

/// The number of a value written as `current`, for a version or a price.
fn number_of(current: &str) -> Option<&str> {
    numbers(current).first().map(|&(s, e)| &current[s..e])
}

fn day_of(written: &str) -> Option<NaiveDate> {
    dates(&written.to_ascii_lowercase()).first().map(|d| d.2)
}

/// Whether `value`, written in `text`, is what the entry calls current.
fn is_current(fact: &Fact, value: &Value, text: &str) -> bool {
    match value.kind {
        FactKind::Date => day_of(&fact.current) == day_of(&text[value.start..value.end]),
        _ => number_of(&fact.current) == Some(&text[value.part.0..value.part.1]),
    }
}

/// How many words of the subject the context holds, when it holds all of them.
fn subject_match(subject: &str, context: &str) -> Option<usize> {
    let subject = subject.to_lowercase();
    let words: Vec<&str> = subject
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !matches!(*w, "the" | "a" | "an" | "of" | "for"))
        .collect();
    (!words.is_empty() && words.iter().all(|w| has_word(context, w))).then_some(words.len())
}

/// `text[start..end]`, widened by whole words until it occurs once in `text`.
fn unique_span(text: &str, mut start: usize, mut end: usize) -> (usize, usize) {
    let once = |s: usize, e: usize| {
        let needle = &text[s..e];
        text.char_indices()
            .filter(|(i, _)| text[*i..].starts_with(needle))
            .count()
            == 1
    };
    while !once(start, end) && (start > 0 || end < text.len()) {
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
    (start, end)
}

fn edit(text: &str, at: (usize, usize), part: (usize, usize), new: &str, fact: &Fact) -> Found {
    let (start, end) = unique_span(text, at.0, at.1);
    Found::Edit {
        find: text[start..end].to_owned(),
        replace: format!("{}{new}{}", &text[start..part.0], &text[part.1..end]),
        fact: fact.id.clone(),
    }
}

pub(super) fn scan(text: &str, context: Option<&str>, code: bool, facts: &[&Fact]) -> Vec<Found> {
    let masked = if code {
        text.to_owned()
    } else {
        mask_tags(text)
    };
    let context = context.map(|c| mask_tags(c).to_lowercase());
    let mut out = Vec::new();
    // Code is one piece: it has no sentences and no past.
    let pieces = if code {
        vec![(0, text.len())]
    } else {
        sentences(&masked)
    };
    for (from, to) in pieces {
        let sentence = &masked[from..to];
        let lower = sentence.to_lowercase();
        if !code && HISTORY.iter().any(|cue| has_word(&lower, cue)) {
            continue;
        }
        for fact in facts.iter().filter(|f| f.kind == FactKind::Rename) {
            let Some(former) = fact.former.as_deref() else {
                continue;
            };
            for at in word_positions(sentence, former) {
                let span = (from + at, from + at + former.len());
                // The new name may hold the old one.
                let renamed = masked
                    .match_indices(&fact.current)
                    .any(|(i, _)| i <= span.0 && i + fact.current.len() >= span.1);
                if !renamed {
                    out.push(edit(text, span, span, &fact.current, fact));
                }
            }
        }
        // A command pins what it pins; only a new name changes code.
        if code {
            continue;
        }
        let about = context.as_deref().unwrap_or(&lower);
        let place = Sentence {
            text,
            from,
            words: sentence,
            about,
            values: values(sentence),
        };
        for value in &place.values {
            judge(&place, value, facts, &mut out);
        }
    }
    out
}

/// One sentence of a text and the values read in it.
struct Sentence<'a> {
    text: &'a str,
    /// Where the sentence starts in `text`.
    from: usize,
    words: &'a str,
    /// The text that names a value's subject.
    about: &'a str,
    values: Vec<Value>,
}

fn judge(place: &Sentence<'_>, value: &Value, facts: &[&Fact], out: &mut Vec<Found>) {
    let matches: Vec<(usize, &Fact)> = facts
        .iter()
        .filter(|f| f.kind == value.kind)
        .filter_map(|&f| subject_match(&f.subject, place.about).map(|score| (score, f)))
        .collect();
    // The value is some entry's current one: nothing to do.
    let best = matches.iter().map(|m| m.0).max();
    let closest: Vec<&Fact> = matches
        .iter()
        .filter(|m| Some(m.0) == best)
        .map(|m| m.1)
        .collect();
    if closest.iter().any(|f| is_current(f, value, place.words)) {
        return;
    }
    let words = place.words[value.start..value.end].to_owned();
    let alone = place.values.iter().filter(|v| v.kind == value.kind).count() == 1;
    match closest.as_slice() {
        // One entry and one value: the sheet shows which is old.
        [fact] if alone => {
            let at = (place.from + value.start, place.from + value.end);
            match value.kind {
                FactKind::Date => out.push(edit(place.text, at, at, &fact.current, fact)),
                _ => match number_of(&fact.current) {
                    Some(new) => {
                        let part = (place.from + value.part.0, place.from + value.part.1);
                        out.push(edit(place.text, at, part, new, fact));
                    }
                    None => out.push(Found::Check { words }),
                },
            }
        }
        // Past dates without an entry belong to the site audit.
        _ if value.kind == FactKind::Date => {}
        // A bare `2.4` that no entry speaks of may be any number.
        [] if value.kind == FactKind::Version && !value.marked => {}
        _ => {
            let listed_elsewhere = facts
                .iter()
                .any(|f| f.kind == value.kind && is_current(f, value, place.words));
            if !listed_elsewhere {
                out.push(Found::Check { words });
            }
        }
    }
}
