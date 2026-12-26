//! `ask-site`: a question box answered from the site's own pages.
//!
//! Without JavaScript it is a form for the site's search page. With it, the
//! theme script asks the site and shows the answer under the form.

use serde_json::json;

use super::sections::{esc, inline, only, text};
use super::{BlockPayload, Builtin, ResolveContext};
use crate::layout::MapSettings;

/// Each setting and the most characters it takes, as the schema declares.
const LIMITS: &[(&str, usize)] = &[("heading", 200), ("placeholder", 100), ("button_label", 40)];

fn check(s: &MapSettings) -> Vec<String> {
    let keys: Vec<&str> = LIMITS.iter().map(|(key, _)| *key).collect();
    let mut errors = only(s, &keys);
    for (key, max) in LIMITS {
        match s.get(key).map(|v| v.as_str()) {
            Some(None) => errors.push(format!("{key} must be text")),
            Some(Some(v)) if v.chars().count() > *max => {
                errors.push(format!("{key} is longer than {max} characters"));
            }
            _ => {}
        }
    }
    errors
}

/// The box, or nothing for somebody who may not ask. The editor always shows
/// it, so that it can be placed and styled.
fn resolve<'a>(
    ctx: &'a ResolveContext<'a>,
    settings: &'a MapSettings,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<BlockPayload, String>> + Send + 'a>>
{
    let payload = if ctx.editor || ctx.queries.may_ask() {
        BlockPayload::Html(form(settings))
    } else {
        BlockPayload::Empty
    };
    Box::pin(std::future::ready(Ok(payload)))
}

fn form(settings: &MapSettings) -> String {
    let given = |key: &str| text(settings, key).filter(|t| !t.trim().is_empty());
    let heading = given("heading").map_or_else(String::new, |h| {
        format!("<h2 class=\"vy-section-title\">{}</h2>", inline(&h))
    });
    let placeholder =
        given("placeholder").map_or_else(String::new, |p| format!(" placeholder=\"{}\"", esc(&p)));
    let button = given("button_label").unwrap_or_else(|| "Ask".to_owned());
    format!(
        "<div class=\"vy-ask\">{heading}\
         <form class=\"vy-ask-form\" action=\"/search\" method=\"get\">\
         <label class=\"vy-ask-field\"><span>Your question</span>\
         <input type=\"search\" name=\"s\" maxlength=\"500\" required autocomplete=\"off\"{placeholder}>\
         </label><button type=\"submit\" class=\"vy-button\">{}</button></form>\
         <div class=\"vy-ask-answer\" role=\"group\" aria-label=\"Answer\" aria-live=\"polite\"></div></div>",
        esc(&button)
    )
}

pub(super) fn kinds() -> Vec<Builtin> {
    vec![Builtin {
        kind: "ask-site",
        description: "Question box answered by AI from this site's pages, for people who may ask",
        schema: json!({
            "type": "object",
            "properties": {
                "heading": {"type": "string", "maxLength": 200},
                "placeholder": {"type": "string", "maxLength": 100},
                "button_label": {"type": "string", "maxLength": 40}
            },
            "additionalProperties": false
        }),
        check,
        resolve_fn: resolve,
        container: false,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(v: serde_json::Value) -> MapSettings {
        serde_json::from_value(v).expect("settings")
    }

    #[test]
    fn the_box_is_a_search_form_and_escapes_what_the_author_wrote() {
        let html = form(&settings(json!({
            "heading": "Ask <script>us</script>",
            "placeholder": "\"><b>",
            "button_label": "<i>Go</i>"
        })));
        assert!(html.contains("action=\"/search\" method=\"get\""), "{html}");
        assert!(html.contains("name=\"s\""), "{html}");
        assert!(html.contains("<label"), "{html}");
        assert!(html.contains("aria-live=\"polite\""), "{html}");
        assert!(html.contains("aria-label=\"Answer\""), "{html}");
        for raw in ["<script>", "<b>", "<i>"] {
            assert!(!html.contains(raw), "{raw} in {html}");
        }
    }

    #[test]
    fn empty_settings_fall_back() {
        let html = form(&settings(json!({"heading": " ", "button_label": ""})));
        assert!(!html.contains("<h2"), "{html}");
        assert!(!html.contains("placeholder"), "{html}");
        assert!(html.contains(">Ask</button>"), "{html}");
    }

    #[test]
    fn settings_are_checked() {
        assert!(check(&settings(json!({"heading": "Ask"}))).is_empty());
        assert_eq!(check(&settings(json!({"heading": 3}))).len(), 1);
        assert_eq!(check(&settings(json!({"titel": "Ask"}))).len(), 1);
        for (key, max) in LIMITS {
            let at = settings(json!({*key: "é".repeat(*max)}));
            assert!(check(&at).is_empty(), "{key}");
            let over = settings(json!({*key: "é".repeat(max + 1)}));
            assert_eq!(check(&over).len(), 1, "{key}");
        }
    }
}
