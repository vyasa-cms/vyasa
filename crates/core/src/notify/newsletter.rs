//! The words of the newsletter mail for one entry: the author's own
//! subject, preview line and summary, or the title and excerpt.

use serde_json::Value;

/// Meta key of the author's subject.
pub const SUBJECT: &str = "newsletter_subject";
/// Meta key of the line an inbox shows beside the subject.
pub const PREVIEW: &str = "newsletter_preview";
/// Meta key of the text above the link.
pub const SUMMARY: &str = "newsletter_summary";

/// Longest subject the author can set, in characters.
pub const SUBJECT_MAX: usize = 60;
/// Longest preview line, in characters.
pub const PREVIEW_MAX: usize = 110;
/// Longest summary, in characters.
pub const SUMMARY_MAX: usize = 1_200;

/// What one mail says about an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewsletterText {
    /// The whole subject line.
    pub subject: String,
    /// First line of the body; empty when the author set none.
    pub preview: String,
    /// The text above the link; may be empty.
    pub summary: String,
}

impl NewsletterText {
    /// The author's texts from the entry's `meta`, each falling back on its
    /// own. Meta is stored as any API client sent it, so the limits and the
    /// single line of a subject are enforced here.
    #[must_use]
    pub fn of(site: &str, title: &str, excerpt: &str, meta: &Value) -> Self {
        let own = |key: &str| meta.get(key).and_then(Value::as_str).unwrap_or("");
        let subject = shorten(&one_line(own(SUBJECT)), SUBJECT_MAX);
        let summary = shorten(&paragraphs(own(SUMMARY)), SUMMARY_MAX);
        Self {
            subject: if subject.is_empty() {
                one_line(&format!("{site}: {title}"))
            } else {
                subject
            },
            preview: shorten(&one_line(own(PREVIEW)), PREVIEW_MAX),
            summary: if summary.is_empty() {
                excerpt.trim().to_owned()
            } else {
                summary
            },
        }
    }
}

/// Folds every run of white space and control characters to one space.
fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Keeps line breaks, at most one blank line in a row.
fn paragraphs(text: &str) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in text.lines().map(one_line) {
        if line.is_empty() {
            blank = true;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank { "\n\n" } else { "\n" });
        }
        blank = false;
        out.push_str(&line);
    }
    out
}

/// Cuts at the last space inside the limit and marks the cut.
fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    // A word that ends exactly at the cut is whole.
    let ends_whole = text[head.len()..].starts_with(char::is_whitespace);
    let kept = if ends_whole {
        head.as_str()
    } else {
        head.rfind(char::is_whitespace)
            .map_or(head.as_str(), |at| &head[..at])
    };
    format!("{}…", kept.trim_end())
}

#[cfg(test)]
mod tests {
    use super::{NewsletterText, PREVIEW_MAX, SUBJECT_MAX, SUMMARY_MAX};
    use serde_json::json;

    fn of(meta: &serde_json::Value) -> NewsletterText {
        NewsletterText::of("Notes", "A Post", " The excerpt. ", meta)
    }

    #[test]
    fn without_own_texts_the_title_and_excerpt_are_used() {
        for meta in [
            json!({}),
            json!(null),
            json!({"newsletter_subject": " \n", "newsletter_preview": "", "newsletter_summary": 7}),
        ] {
            let text = of(&meta);
            assert_eq!(text.subject, "Notes: A Post");
            assert_eq!(text.preview, "");
            assert_eq!(text.summary, "The excerpt.");
        }
    }

    #[test]
    fn each_own_text_stands_by_itself() {
        let text = of(&json!({"newsletter_subject": "Read this"}));
        assert_eq!(text.subject, "Read this");
        assert_eq!(text.summary, "The excerpt.");
        let text = of(&json!({"newsletter_summary": "Mine."}));
        assert_eq!(text.subject, "Notes: A Post");
        assert_eq!(text.summary, "Mine.");
    }

    #[test]
    fn subject_and_preview_are_one_line() {
        let text = of(&json!({
            "newsletter_subject": "One\r\nBcc: x@example.test",
            "newsletter_preview": "Two\n\nlines\u{0}here",
        }));
        assert_eq!(text.subject, "One Bcc: x@example.test");
        assert_eq!(text.preview, "Two lines here");
        assert_eq!(
            NewsletterText::of("Notes", "A\nPost", "", &json!({})).subject,
            "Notes: A Post"
        );
    }

    #[test]
    fn a_summary_keeps_its_paragraphs() {
        let text = of(&json!({"newsletter_summary": "\nOne.\r\n\n\n\nTwo.\nThree.\n"}));
        assert_eq!(text.summary, "One.\n\nTwo.\nThree.");
    }

    #[test]
    fn long_texts_are_cut_between_words() {
        let long = "né ".repeat(1_000);
        let text = of(&json!({
            "newsletter_subject": long,
            "newsletter_preview": long,
            "newsletter_summary": long,
        }));
        for (got, max) in [
            (&text.subject, SUBJECT_MAX),
            (&text.preview, PREVIEW_MAX),
            (&text.summary, SUMMARY_MAX),
        ] {
            assert!(got.chars().count() <= max, "{got}");
            assert!(got.ends_with("né…"), "{got}");
        }
        let exact = "x".repeat(SUBJECT_MAX);
        assert_eq!(of(&json!({"newsletter_subject": exact})).subject, exact);
        let one_word = of(&json!({"newsletter_subject": "é".repeat(SUBJECT_MAX + 1)}));
        assert_eq!(one_word.subject.chars().count(), SUBJECT_MAX);
    }
}
