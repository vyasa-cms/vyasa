//! The check of an answer's text: short, plain, and with no address the
//! host did not write.

use std::collections::HashSet;

use super::WORDS_MAX;

/// The longest answer in characters, for languages that do not part words.
const CHARS_MAX: usize = 1_500;

const EMPTY: &str = "the answer is empty";
const TOO_LONG: &str = "the answer is too long; write at most 150 words";
const ADDRESS: &str = "the answer holds a link or a web address; leave it out, \
the site adds the links itself";
const UNKNOWN_NAME: &str = "the answer names a file or an address that is on none of the pages \
you cited; leave it out";

/// What a visitor can be sent to, whatever stands around it.
const LINK_MARKS: &[&str] = &["://", "www.", "mailto:", "](", "][", "<a ", "href="];

/// The answer as it may be shown, or why it may not.
///
/// `cited` is what the run gave the model of the cited pages: their titles
/// and texts.
pub(super) fn answer(text: &str, cited: &[&str]) -> Result<String, &'static str> {
    let shown = clean(text);
    // Joiners shape words in some scripts, so they stay in the answer. The
    // checks do not see them: they would hide an address.
    let seen: String = shown.chars().filter(|c| !is_joiner(*c)).collect();
    if seen.trim().is_empty() {
        return Err(EMPTY);
    }
    if seen.split_whitespace().count() > WORDS_MAX || seen.chars().count() > CHARS_MAX {
        return Err(TOO_LONG);
    }
    let line = seen
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if LINK_MARKS.iter().any(|mark| line.contains(mark)) || has_network_path(&line) {
        return Err(ADDRESS);
    }
    let named = names(&line);
    if named.iter().any(|name| name.has_path) {
        return Err(ADDRESS);
    }
    if !named.is_empty() {
        let pages: Vec<String> = cited.iter().map(|page| page.to_lowercase()).collect();
        let known: HashSet<String> = pages
            .iter()
            .flat_map(|page| names(page))
            .flat_map(|name| {
                // A page about `data.csv` lets an answer say "a .csv file".
                let ending = name.text.rfind('.').map(|at| name.text[at..].to_owned());
                ending.into_iter().chain([name.text])
            })
            .collect();
        if named.iter().any(|name| !known.contains(&name.text)) {
            return Err(UNKNOWN_NAME);
        }
    }
    Ok(shown)
}

/// The text without characters a reader cannot see.
fn clean(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter_map(|c| match c {
            '\n' => Some('\n'),
            '\t' => Some(' '),
            c if c.is_control() || is_hidden(c) => None,
            c => Some(c),
        })
        .collect();
    kept.trim().to_owned()
}

const fn is_joiner(c: char) -> bool {
    matches!(c, '\u{200C}' | '\u{200D}')
}

/// Zero-width characters and those that change the reading direction.
const fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Whether `text` has an address without its scheme: `//example.com`. A `//`
/// inside a word (`7//2`) or before a space is none.
fn has_network_path(text: &str) -> bool {
    text.match_indices("//").any(|(at, mark)| {
        let before = text[..at].chars().next_back();
        let after = text[at + mark.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric)
            && after.is_some_and(|c| c.is_alphanumeric() || c == '[')
    })
}

struct Name {
    /// With its leading dot only when it has no other: `.env`.
    text: String,
    /// A `/` follows: an address, not a file name.
    has_path: bool,
}

/// The dotted names in `text`: `example.com`, `config.toml`, `.env`, `10.0.0.1`.
/// Numbers and versions such as `1.5` or `v0.4.9` are none.
fn names(text: &str) -> Vec<Name> {
    let text = with_plain_dots(text);
    let mut found = Vec::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find(is_name_char) {
        let run = &rest[start..];
        let end = run.find(|c| !is_name_char(c)).unwrap_or(run.len());
        let (run, after) = run.split_at(end);
        // After an ellipsis a dot is not the start of a name.
        if let Some(name) = dotfile(run.split("..").next().unwrap_or(run)) {
            found.push(Name {
                text: name.to_owned(),
                // `.github/workflows` is a folder.
                has_path: false,
            });
        }
        let mut parts = run.split("..").peekable();
        while let Some(part) = parts.next() {
            let name = part.trim_matches(['.', '-', '_']);
            if is_name(name) {
                found.push(Name {
                    text: name.to_owned(),
                    has_path: parts.peek().is_none() && after.starts_with('/'),
                });
            }
        }
        rest = after;
    }
    found
}

/// `text` with the characters that work as a dot in an address written as one.
/// The full stop of Chinese and Japanese ends a sentence, often without a
/// space after it: it counts only between two ASCII letters or digits.
fn with_plain_dots(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut before = None;
    while let Some(c) = chars.next() {
        let dot = match c {
            '\u{FF0E}' | '\u{2024}' => true,
            '\u{3002}' | '\u{FF61}' => [before, chars.peek().copied()]
                .iter()
                .all(|c| c.is_some_and(|c| c.is_ascii_alphanumeric())),
            _ => false,
        };
        plain.push(if dot { '.' } else { c });
        before = Some(c);
    }
    plain
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-' | '_')
}

/// `text` as the name of a file with nothing before its only dot: `.env`.
fn dotfile(text: &str) -> Option<&str> {
    let name = text.trim_end_matches(['.', '-', '_']);
    let rest = name.strip_prefix('.')?;
    (rest.starts_with(|c: char| c.is_ascii_alphabetic()) && !rest.contains('.')).then_some(name)
}

/// The file extensions of one letter. Not `a` and `d`: `bl.a.` and `Ph.D.`
/// are abbreviations.
const SHORT_EXTENSIONS: &[&str] = &["c", "h", "m", "o", "r", "s", "z"];

fn is_name(text: &str) -> bool {
    let labels: Vec<&str> = text.split('.').collect();
    let Some((last, before)) = labels.split_last() else {
        return false;
    };
    if before.is_empty() {
        return false;
    }
    let word = last.chars().any(char::is_alphabetic) && last.chars().count() >= 2;
    let numeric = labels.len() == 4
        && labels
            .iter()
            .all(|label| !label.is_empty() && label.chars().all(|c| c.is_ascii_digit()));
    // `main.c`, but not `a.m.` or `Dr. h.c.`
    let short = SHORT_EXTENSIONS.contains(last)
        && before.last().is_some_and(|label| {
            label.chars().count() >= 2 && label.chars().any(char::is_alphabetic)
        });
    word || short || numeric
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "Edit config.toml, then open Node.js. The server listens on 10.0.0.1.";

    #[test]
    fn an_address_in_the_answer_is_refused() {
        for text in [
            "See https://example.com for more.",
            "See HTTP://EXAMPLE.COM.",
            "See www.example.org.",
            "Write to mailto:a@example.org.",
            "See [the guide](guide).",
            "See [the guide][1].",
            "See <a\nhref=x>the guide</a>.",
            "Open config.toml/setup.",
            "Open example.org/pay now.",
            "Open exa\u{200B}mple.org/pay now.",
            "Open exa\u{200D}mple.org/pay now.",
            "Open example\u{FF0E}org/pay now.",
            "Open example\u{3002}org/pay now.",
            "Open example\u{FF61}org/pay now.",
            // The page has this name, but not as an address.
            "Open //10.0.0.1.",
            "Open (//node.js).",
            "Open //localhost.",
        ] {
            assert_eq!(answer(text, &[PAGE]), Err(ADDRESS), "{text}");
        }
    }

    #[test]
    fn a_name_no_cited_page_has_is_refused() {
        for text in [
            "Open example.org now.",
            "Write to help@example.org.",
            "Use 10.0.0.2.",
            "Edit other.toml...then restart.",
            "Edit .env.",
            "Edit .gitignore, then go on.",
            "Edit missing.c.",
            "Include missing.h first.",
        ] {
            assert_eq!(answer(text, &[PAGE]), Err(UNKNOWN_NAME), "{text}");
        }
    }

    #[test]
    fn a_file_name_in_an_answer_is_kept() {
        for text in [
            "Edit config.toml.",
            "Edit CONFIG.toml, e.g. with Node.js...",
            "The server listens on 10.0.0.1.",
            "Version 1.5, or v0.4.9, costs $5.50/month, i.e. less.",
            "Open the page at 9 a.m. and wait... Then go on.",
            "Wait...then go on ...or not.",
            "Edit the .toml file.",
            "Ask a Ph.D. or a Dr.h.c., bl.a. in the U.S. or for 10.x.",
            "7//2 is 3 // rounded down.",
            "配達は一日です。送料は無料です。",
            "使用 Docker。然后重启。",
        ] {
            assert_eq!(answer(text, &[PAGE]).as_deref(), Ok(text), "{text}");
        }
    }

    #[test]
    fn a_short_file_name_of_a_cited_page_is_kept() {
        let page = "Copy .env and .gitignore into .github/workflows, then build main.c.";
        for text in [
            "Copy .env.",
            "Copy .gitignore into .github/workflows.",
            "Build MAIN.C.",
        ] {
            assert_eq!(answer(text, &[page]).as_deref(), Ok(text), "{text}");
        }
    }

    #[test]
    fn a_long_or_empty_answer_is_refused() {
        assert_eq!(answer(" \u{200B}\n", &[]), Err(EMPTY));
        assert_eq!(answer("\u{200D}", &[]), Err(EMPTY));
        assert!(answer(&"word ".repeat(150), &[]).is_ok());
        assert_eq!(answer(&"word ".repeat(151), &[]), Err(TOO_LONG));
        assert_eq!(answer(&"字".repeat(CHARS_MAX + 1), &[]), Err(TOO_LONG));
    }

    #[test]
    fn hidden_characters_are_taken_out() {
        assert_eq!(
            answer("One\u{202E} two\u{0007}\tthree\nन\u{200D}", &[]).as_deref(),
            Ok("One two three\nन\u{200D}")
        );
    }
}
