//! The facts of a text that code can see: numbers, versions and names.

use std::collections::HashSet;

use unicode_script::{Script, UnicodeScript};

/// Every word of `text`, as [`facts`] compares them.
pub(crate) fn words(text: &str) -> HashSet<String> {
    tokens(text).into_iter().map(|t| t.word).collect()
}

/// The numbers, versions and names in `text`, in order.
///
/// A name is a word with a capital inside a sentence, a word with a capital
/// or a digit after its first character, or any word between backticks. A
/// word that only starts a sentence with a capital says nothing about being
/// a name, so it is not one.
pub(crate) fn facts(text: &str) -> Vec<String> {
    tokens(text)
        .into_iter()
        .filter(|t| t.code || is_fact(&t.word, t.starts_sentence))
        .map(|t| t.word)
        .collect()
}

/// Whether most letters of `text` belong to a script written without
/// spaces between words, where counting words by spaces means nothing.
pub(super) fn is_unspaced(text: &str) -> bool {
    let (mut unspaced, mut letters) = (0_usize, 0_usize);
    for c in text.chars().filter(|c| c.is_alphabetic()) {
        letters += 1;
        unspaced += usize::from(matches!(
            c.script(),
            Script::Han
                | Script::Hiragana
                | Script::Katakana
                | Script::Thai
                | Script::Lao
                | Script::Khmer
                | Script::Myanmar
                | Script::Tibetan
        ));
    }
    unspaced * 2 > letters
}

struct Token {
    word: String,
    /// The first word of a sentence, where a capital means nothing.
    starts_sentence: bool,
    /// Written between backticks.
    code: bool,
}

fn is_fact(word: &str, starts_sentence: bool) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_numeric() || chars.any(|c| c.is_uppercase() || c.is_numeric()) {
        return true;
    }
    // "I", "I'm": a pronoun, not a name.
    let pronoun = word == "I" || word.starts_with("I'");
    first.is_uppercase() && !starts_sentence && !pronoun
}

fn tokens(text: &str) -> Vec<Token> {
    let text = join_thousands(&text.replace('\u{2019}', "'").replace('\u{2212}', "-"));
    let mut out = Vec::new();
    let mut starts_sentence = true;
    let mut code = false;
    for chunk in text.split_whitespace() {
        let mut word = String::new();
        let mut push = |word: &mut String, code: bool| {
            for part in split_compound(clean(word)) {
                out.push(Token {
                    word: part.to_owned(),
                    starts_sentence: std::mem::take(&mut starts_sentence),
                    code,
                });
            }
            word.clear();
        };
        let mut chars = chunk.chars().peekable();
        while let Some(c) = chars.next() {
            let decimal_comma = c == ','
                && word.ends_with(|p: char| p.is_numeric())
                && chars.peek().is_some_and(|n| n.is_numeric());
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '\'') || decimal_comma {
                word.push(c);
                continue;
            }
            push(&mut word, code);
            if c == '`' {
                code = !code;
            }
        }
        push(&mut word, code);
        if ends_sentence(chunk) {
            starts_sentence = true;
        }
    }
    out
}

/// A word without the punctuation around it and without a possessive `'s`.
fn clean(word: &str) -> &str {
    let edge = |c: char| !c.is_alphanumeric();
    let trimmed = word.trim_matches(edge);
    let start = word.len() - word.trim_start_matches(edge).len();
    // A minus belongs to its number: -12 is not 12.
    let signed = trimmed.starts_with(char::is_numeric) && word[..start].ends_with('-');
    let word = &word[start - usize::from(signed)..start + trimmed.len()];
    word.strip_suffix("'s")
        .unwrap_or(word)
        .trim_end_matches(edge)
}

/// `3-day` is the number 3 and a word, but `GPT-4` and `2024-01-05` are one
/// name and one date: a compound comes apart only before a plain lower-case
/// word.
fn split_compound(word: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = word;
    while let Some((head, tail)) = rest.rsplit_once('-') {
        if tail.is_empty() || !tail.chars().all(char::is_lowercase) {
            break;
        }
        parts.push(tail);
        rest = head;
    }
    parts.push(rest);
    parts.reverse();
    parts.retain(|p| !p.is_empty());
    parts
}

/// Whether the next word starts a sentence. The stop of "e.g." or "U.S."
/// ends none.
fn ends_sentence(chunk: &str) -> bool {
    let end = chunk.trim_end_matches(|c: char| !c.is_alphanumeric() && !".!?:\u{2026}".contains(c));
    let Some(body) = end.strip_suffix(['.', '!', '?', ':', '\u{2026}']) else {
        return false;
    };
    let body = body.trim_start_matches(|c: char| !c.is_alphanumeric());
    let abbreviation = body.contains('.')
        && body
            .split('.')
            .all(|p| p.chars().count() == 1 && p.chars().all(char::is_alphabetic));
    !abbreviation
}

/// Drops the separators of `1,000`, `1 000` (with a fixed space) and
/// `1'000`, so a number compares equal however it is grouped.
fn join_thousands(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let digit = |i: usize| chars.get(i).is_some_and(char::is_ascii_digit);
    let mut out = String::with_capacity(text.len());
    // Digits since the last separator or non-digit, and whether they can be
    // a group of a grouped number.
    let mut run = 0_usize;
    let mut grouped = true;
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_digit() {
            run += 1;
        } else {
            let separator = matches!(c, ',' | '\'' | '\u{a0}' | '\u{202f}' | '\u{2009}');
            let three = digit(i + 1) && digit(i + 2) && digit(i + 3) && !digit(i + 4);
            let head = (1..=3).contains(&run) && grouped;
            run = 0;
            if separator && head && three {
                continue;
            }
            // After a decimal point or a letter no group can start.
            grouped = !(c == '.' || c.is_alphabetic());
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minus_sign_is_part_of_its_number() {
        assert_eq!(
            facts("It fell to (-12), then \u{2212}5, after a 3-day wait."),
            ["-12", "-5", "3"]
        );
    }

    #[test]
    fn numbers_versions_and_names_are_facts() {
        assert_eq!(
            facts("Vyasa uses PostgreSQL 16.2 and saves 40% with `serde` in a 3-day test."),
            ["PostgreSQL", "16.2", "40", "serde", "3"]
        );
        assert_eq!(facts("We asked Ada. She said I'm right."), ["Ada"]);
        assert_eq!(facts("Use a store, e.g. Redis: It works."), ["Redis"]);
        assert_eq!(
            facts("GPT-4 came before iOS (2024-01-05)."),
            ["GPT-4", "iOS", "2024-01-05"]
        );
        assert!(facts("The open-source way is good.").is_empty());
    }

    #[test]
    fn numbers_compare_without_thousands_separators() {
        for text in ["1,000,000", "1\u{a0}000\u{202f}000", "1'000'000", "1000000"] {
            assert_eq!(facts(text), ["1000000"], "{text}");
        }
        assert_eq!(
            facts("2,5 or 1.234,567 or 2024,1000"),
            ["2,5", "1.234,567", "2024,1000"]
        );
    }

    #[test]
    fn a_possessive_is_the_same_name() {
        assert!(words("Vyasa\u{2019}s editor").contains("Vyasa"));
    }

    #[test]
    fn scripts_without_spaces_are_seen() {
        assert!(is_unspaced("これはテストです。Vyasa"));
        assert!(is_unspaced("ภาษาไทย"));
        assert!(!is_unspaced("Das ist ein Test 漢字"));
        assert!(!is_unspaced("한국어 문장은 띄어쓰기를 한다"));
        assert!(!is_unspaced("123"));
    }
}
