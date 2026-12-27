//! The page's one `FAQPage`: collected from what rendered, written once.
//!
//! Search engines ask for a single `FAQPage` per page. A page can hold
//! questions in several places (the entry's own FAQ and any number of FAQ
//! sections), so no block writes structured data itself. FAQ sections
//! report their questions while they resolve, and [`page_schema`] joins
//! them with the entry's into one script on the finished page.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

/// A question and its answer, as plain text.
pub type QuestionAnswer = (String, String);

/// Where `page` first prints `html` outside an HTML comment: a section a
/// theme comments out is not on the page.
fn printed_at(page: &str, html: &str) -> Option<usize> {
    page.match_indices(html).map(|(at, _)| at).find(|&at| {
        page[..at]
            .rfind("<!--")
            .is_none_or(|open| page[open + 4..at].contains("-->"))
    })
}

/// Questions reported by the FAQ sections of one page render.
///
/// Each entry keeps the section's HTML, because a section can resolve and
/// still not be printed by the template: only one that is really on the
/// page may be described to a search engine.
#[derive(Debug, Default)]
pub(crate) struct FaqCollector(Mutex<Vec<(String, Vec<QuestionAnswer>)>>);

impl FaqCollector {
    /// An empty collector.
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// Reports a rendered section and its questions.
    pub(crate) fn add(&self, html: &str, pairs: Vec<QuestionAnswer>) {
        if pairs.is_empty() {
            return;
        }
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((html.to_owned(), pairs));
    }

    /// The questions of the sections that `page` contains, in page order.
    fn on_page(&self, page: &str) -> Vec<QuestionAnswer> {
        let sections = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut found: Vec<(usize, &[QuestionAnswer])> = sections
            .iter()
            .filter_map(|(html, pairs)| Some((printed_at(page, html)?, pairs.as_slice())))
            .collect();
        found.sort_by_key(|(at, _)| *at);
        found
            .into_iter()
            .flat_map(|(_, pairs)| pairs.iter().cloned())
            .collect()
    }
}

/// The questions of a faq section's `items`, leaving out any without both
/// a question and an answer.
pub(crate) fn item_pairs(items: &[serde_json::Value]) -> Vec<QuestionAnswer> {
    let text = |item: &serde_json::Value, key: &str| {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    };
    items
        .iter()
        .filter_map(|item| Some((text(item, "title")?, text(item, "body")?)))
        .collect()
}

/// The page's `FAQPage` script: the entry's questions first, then those of
/// the sections `page` contains. `None` when there are none.
///
/// A question asked twice (same words, whatever the case and spacing) is
/// written once, with its first answer.
pub(crate) fn page_schema(
    entry: &[QuestionAnswer],
    sections: &FaqCollector,
    page: &str,
) -> Option<String> {
    let mut asked = HashSet::new();
    let entities: Vec<serde_json::Value> = entry
        .iter()
        .cloned()
        .chain(sections.on_page(page))
        .filter(|(question, _)| asked.insert(fold(question)))
        .map(|(question, answer)| {
            serde_json::json!({
                "@type": "Question",
                "name": question,
                "acceptedAnswer": {"@type": "Answer", "text": answer}
            })
        })
        .collect();
    if entities.is_empty() {
        return None;
    }
    let doc = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "FAQPage",
        "mainEntity": entities,
    });
    // `</script>` in an answer would close the element early, and
    // `<!--<script` would keep the real end tag from closing it.
    let json = doc.to_string().replace('<', "\\u003c");
    Some(format!(
        "<script type=\"application/ld+json\">{json}</script>"
    ))
}

/// Puts `script` at the end of the page's `<head>`, or before `</body>`
/// (else at the very end) when a theme's template has no head.
pub(crate) fn insert_schema(mut html: String, script: &str) -> String {
    let at = html
        .find("</head>")
        .or_else(|| html.rfind("</body>"))
        .unwrap_or(html.len());
    html.insert_str(at, script);
    html
}

/// A question as compared with another: lower case, single spaces.
fn fold(question: &str) -> String {
    question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qa(q: &str, a: &str) -> QuestionAnswer {
        (q.to_owned(), a.to_owned())
    }

    fn questions(script: &str) -> Vec<(String, String)> {
        let json = script
            .strip_prefix("<script type=\"application/ld+json\">")
            .and_then(|s| s.strip_suffix("</script>"))
            .expect("one script");
        let doc: serde_json::Value = serde_json::from_str(json).expect("valid JSON");
        assert_eq!(doc["@type"], "FAQPage");
        doc["mainEntity"]
            .as_array()
            .expect("questions")
            .iter()
            .map(|q| {
                qa(
                    q["name"].as_str().expect("name"),
                    q["acceptedAnswer"]["text"].as_str().expect("answer"),
                )
            })
            .collect()
    }

    #[test]
    fn a_repeated_question_is_written_once_with_the_first_answer() {
        let sections = FaqCollector::new();
        sections.add(
            "<i>s</i>",
            vec![qa("what  IS it?", "second"), qa("New?", "yes")],
        );
        let script =
            page_schema(&[qa("What is it?", "first")], &sections, "<i>s</i>").expect("script");
        assert_eq!(
            questions(&script),
            [qa("What is it?", "first"), qa("New?", "yes")]
        );
    }

    #[test]
    fn sections_follow_page_order_and_unprinted_ones_are_left_out() {
        let sections = FaqCollector::new();
        sections.add("<i>late</i>", vec![qa("B?", "b")]);
        sections.add("<i>hidden</i>", vec![qa("C?", "c")]);
        sections.add("<i>early</i>", vec![qa("A?", "a")]);
        let script = page_schema(&[], &sections, "<i>early</i><i>late</i>").expect("script");
        assert_eq!(questions(&script), [qa("A?", "a"), qa("B?", "b")]);
        assert!(page_schema(&[], &sections, "<p>none</p>").is_none());
    }

    #[test]
    fn a_commented_out_section_is_not_on_the_page() {
        let sections = FaqCollector::new();
        sections.add("<i>s</i>", vec![qa("Q?", "A.")]);
        assert!(page_schema(&[], &sections, "<!--<i>s</i>-->").is_none());
        let script = page_schema(&[], &sections, "<!--<i>s</i>--><i>s</i>").expect("script");
        assert_eq!(questions(&script), [qa("Q?", "A.")]);
    }

    #[test]
    fn an_answer_cannot_close_the_script() {
        for answer in ["</script><script>alert(1)</script>", "<!--<script>"] {
            let asked = [qa("Q?", answer)];
            let script = page_schema(&asked, &FaqCollector::new(), "").expect("script");
            assert_eq!(script.matches('<').count(), 2, "{script}");
            assert_eq!(questions(&script), asked);
        }
    }

    #[test]
    fn items_without_a_question_or_an_answer_are_skipped() {
        let items = serde_json::json!([
            {"title": "Q?", "body": "A."}, {"title": "Only?"}, {"title": " ", "body": "A."}, {}
        ]);
        assert_eq!(
            item_pairs(items.as_array().expect("array")),
            [qa("Q?", "A.")]
        );
    }

    #[test]
    fn the_script_goes_into_the_head_when_there_is_one() {
        let put = |html: &str| insert_schema(html.to_owned(), "S");
        assert_eq!(
            put("<head></head><body></body>"),
            "<head>S</head><body></body>"
        );
        assert_eq!(put("<body>x</body>"), "<body>xS</body>");
        assert_eq!(put("x"), "xS");
    }
}
