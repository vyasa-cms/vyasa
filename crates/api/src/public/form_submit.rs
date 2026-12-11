//! `POST /form` — the no-JavaScript handler behind `signup-form`
//! sections.
//!
//! Same discipline as the comment form: a plain urlencoded body (the
//! site runs `script-src 'self'`), a size cap, a honeypot that answers
//! bots with the same page a person gets, and a themed-enough
//! confirmation page instead of a redirect into nothing.
//!
//! `mode=newsletter` starts double opt-in: the address is stored
//! pending and a confirm link goes out; nothing is "subscribed" until
//! the click. `mode=contact` (anything else) lands in the submissions
//! inbox.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};

use crate::state::AppState;

const MAX_BODY_BYTES: usize = 16 * 1024;
/// Longest accepted message; enough for a real note, hostile for spam.
const MAX_MESSAGE: usize = 4000;

/// Most extra fields kept from one contact submission.
const MAX_EXTRA_FIELDS: usize = 20;
/// Longest extra field name and value kept.
const MAX_EXTRA_KEY: usize = 60;
const MAX_EXTRA_VALUE: usize = 1000;
/// Fields the handler reads itself or that steer it; never stored as extras.
const RESERVED: [&str; 8] = [
    "form", "mode", "website", "consent", "name", "email", "message", "path",
];

/// The non-reserved fields of a contact submission (`company`, `role`, a
/// `wants_contact` checkbox ...), as a JSON object for
/// `form_submissions.data`. Capped in count and length; the first value of
/// a repeated name wins.
fn extra_fields(fields: &[(String, String)]) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for (k, v) in fields {
        let key: String = k.trim().chars().take(MAX_EXTRA_KEY).collect();
        if key.is_empty() || RESERVED.contains(&key.as_str()) || out.contains_key(&key) {
            continue;
        }
        if out.len() >= MAX_EXTRA_FIELDS {
            break;
        }
        let value: String = v.trim().chars().take(MAX_EXTRA_VALUE).collect();
        out.insert(key, serde_json::Value::String(value));
    }
    serde_json::Value::Object(out)
}

/// A plausible-enough email: something@something.something. Real
/// validation is the confirm click.
pub(crate) fn email_ok(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && email.len() <= 254
        && !email.contains(char::is_whitespace)
        && !email.contains([',', ';', '<', '>', '"'])
}

/// The tiny confirmation page. Standalone on purpose: a themed render
/// would need the whole pipeline for one sentence.
fn thanks_page(site: &str, message: &str) -> Response {
    let esc = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    Html(format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\">\
         <title>{}</title>\
         <style>body{{font-family:system-ui,sans-serif;display:grid;place-items:center;\
         min-height:100vh;margin:0;background:#fafaf9;color:#1c1917}}\
         main{{max-width:26rem;padding:2rem;text-align:center}}\
         a{{color:inherit}}</style></head><body><main>\
         <h1 style=\"font-size:1.2rem\">{}</h1>\
         <p><a href=\"/\">Back to {}</a></p>\
         </main></body></html>",
        esc(site),
        esc(message),
        esc(site)
    ))
    .into_response()
}

/// Handles one submission.
pub async fn submit(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    // A conversion is counted only for a visitor the analytics counts at all.
    let counted = !crate::analytics::opted_out(&headers)
        && !crate::analytics::is_bot(
            headers
                .get(axum::http::header::USER_AGENT)
                .and_then(|v| v.to_str().ok()),
        );
    if body.len() > MAX_BODY_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "form too large").into_response();
    }
    let fields = super::comment_form::parse_form(&body);
    let get = |name: &str| {
        fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    };
    let site = state
        .options_service
        .site_identity()
        .await
        .map(|i| i.title)
        .ok()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "this site".to_owned());

    // Honeypot: a filled `website` gets the success page and no row —
    // a bot that cannot tell it failed does not adapt.
    if !get("website").is_empty() {
        return thanks_page(&site, "Thanks!");
    }
    // A defined form: its own fields, its own message. Checked before the
    // email test, since a defined form may not have an email field at all.
    let form_slug = get("form");
    if !form_slug.is_empty() {
        if let Some(def) = crate::forms::by_slug(&state, &form_slug).await {
            let path: String = get("path").chars().take(200).collect();
            return match crate::forms::accept(&state, &def, &fields, &path).await {
                Ok(msg) => {
                    if counted {
                        convert(&state, &def.slug);
                    }
                    thanks_page(&site, &msg)
                }
                Err(e) => thanks_page(&site, &format!("{e} — go back and try again.")),
            };
        }
    }
    let email = get("email");
    if !email_ok(&email) {
        return thanks_page(
            &site,
            "That email address doesn't look right — go back and try again.",
        );
    }
    let mode = get("mode");
    let name: String = get("name").chars().take(120).collect();

    if mode == "newsletter" {
        return subscribe(&state, &site, &email, counted).await;
    }
    let form: String = {
        let f = get("form");
        if f.is_empty() {
            "contact".to_owned()
        } else {
            f.chars().take(60).collect()
        }
    };
    let message: String = get("message").chars().take(MAX_MESSAGE).collect();
    match state
        .audience
        .add_submission_with(&form, &name, &email, &message, "", &extra_fields(&fields))
        .await
    {
        Ok(_) => {
            if counted {
                convert(&state, "contact");
            }
            thanks_page(&site, "Thanks — your message has been received.")
        }
        Err(err) => {
            tracing::warn!("form submission failed: {err}");
            thanks_page(
                &site,
                "Something went wrong on our side — please try again.",
            )
        }
    }
}

/// Counts one conversion (`newsletter`, or the form's name) in the audience counters. A lost count is not an error.
fn convert(state: &AppState, name: &str) {
    let audience = state.audience.clone();
    let key = name.to_owned();
    tokio::spawn(async move {
        if let Err(err) = audience
            .count(vyasa_db::repo::audience::dim::CONVERSION, &key, "", 1)
            .await
        {
            tracing::debug!("conversion not recorded: {err}");
        }
    });
}

/// Stores a pending subscriber and sends the confirm link. Without a
/// configured site URL there is no clickable link to send, so the form
/// says so instead of pretending.
async fn subscribe(state: &AppState, site: &str, email: &str, counted: bool) -> Response {
    use rand::Rng as _;
    let Ok(base) = state.options_service.site_url().await else {
        return thanks_page(site, "Subscriptions aren't set up yet.");
    };
    if base.is_empty() {
        return thanks_page(site, "Subscriptions aren't set up yet.");
    }
    let token: String = rand::thread_rng()
        .sample_iter(&rand::distributions::Alphanumeric)
        .take(40)
        .map(char::from)
        .collect();
    let row = match state.audience.upsert_pending(email, &token).await {
        Ok(row) => row,
        Err(err) => {
            tracing::warn!("subscriber upsert failed: {err}");
            return thanks_page(site, "Something went wrong on our side — please try again.");
        }
    };
    if row.status == "confirmed" {
        return thanks_page(site, "You're already subscribed — nothing to do.");
    }
    let ctx = serde_json::json!({
        "site": site,
        "url": format!("{base}/newsletter/confirm?token={}", row.token),
    });
    let queued = vyasa_core::notify::EmailService::new(state.pool.clone())
        .queue(email, "newsletter_confirm", &ctx)
        .await;
    match queued {
        Ok(_) => {
            state.publisher_notify.notify_one();
            if counted {
                convert(state, "newsletter");
            }
            thanks_page(site, "Check your inbox to confirm your subscription.")
        }
        Err(err) => {
            tracing::warn!("confirm email failed: {err}");
            thanks_page(site, "Something went wrong on our side — please try again.")
        }
    }
}

/// `GET /newsletter/confirm?token=` — the double-opt-in click.
pub async fn confirm(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
) -> Response {
    flip(&state, &q.token, "confirmed", "You're subscribed. Welcome!").await
}

/// `GET /newsletter/unsubscribe?token=` — the exit every email carries.
pub async fn unsubscribe(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
) -> Response {
    flip(
        &state,
        &q.token,
        "unsubscribed",
        "You're unsubscribed — no more emails.",
    )
    .await
}

/// Token query for confirm/unsubscribe.
#[derive(serde::Deserialize)]
pub struct TokenQuery {
    /// The secret from the emailed link.
    #[serde(default)]
    pub token: String,
}

async fn flip(state: &AppState, token: &str, status: &str, done: &str) -> Response {
    let site = state
        .options_service
        .site_identity()
        .await
        .map(|i| i.title)
        .ok()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "this site".to_owned());
    if token.is_empty() || token.len() > 100 {
        return thanks_page(&site, "That link is not valid.");
    }
    match state.audience.set_status_by_token(token, status).await {
        Ok(Some(_)) => thanks_page(&site, done),
        Ok(None) => thanks_page(&site, "That link is not valid or has expired."),
        Err(err) => {
            tracing::warn!("subscriber flip failed: {err}");
            thanks_page(
                &site,
                "Something went wrong on our side — please try again.",
            )
        }
    }
}

/// A page with one button. The link in the mail only opens this page; the
/// change happens on the POST, so a mail scanner that fetches every link
/// can neither confirm nor delete anyone's entry.
fn action_page(site: &str, heading: &str, button: &str, action: &str, token: &str) -> Response {
    let esc = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    Html(format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\"><title>{}</title>\
         <style>body{{font-family:system-ui,sans-serif;display:grid;place-items:center;\
         min-height:100vh;margin:0;background:#fafaf9;color:#1c1917}}\
         main{{max-width:26rem;padding:2rem;text-align:center}}\
         button{{font:inherit;padding:.6rem 1.2rem;cursor:pointer}}</style></head><body><main>\
         <h1 style=\"font-size:1.2rem\">{}</h1>\
         <form method=\"post\" action=\"{}\"><input type=\"hidden\" name=\"token\" value=\"{}\">\
         <button type=\"submit\">{}</button></form></main></body></html>",
        esc(site),
        esc(heading),
        action,
        esc(token),
        esc(button)
    ))
    .into_response()
}

/// `GET /form/confirm?token=` — shows the confirm button; changes nothing.
pub async fn form_confirm_page(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
) -> Response {
    let site = site_name(&state).await;
    action_page(&site, "Confirm your entry", "Confirm", "confirm", &q.token)
}

/// `GET /form/delete?token=` — shows the delete button; changes nothing.
pub async fn form_delete_page(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
) -> Response {
    let site = site_name(&state).await;
    action_page(
        &site,
        "Delete your entry?",
        "Delete my entry",
        "delete",
        &q.token,
    )
}

/// `POST /form/confirm` — the click that makes a held entry count.
pub async fn form_confirm(State(state): State<AppState>, body: String) -> Response {
    let site = site_name(&state).await;
    let token = token_of(&body);
    match state
        .audience
        .confirm_submission(&token, crate::forms::PENDING_DAYS)
        .await
    {
        Ok(Some(row)) => {
            if let Some(def) = crate::forms::by_slug(&state, &row.form).await {
                crate::forms::notify_owner(&state, &def, &[], &row.path, false).await;
            }
            thanks_page(&site, "Thanks — your entry is confirmed.")
        }
        Ok(None) => thanks_page(&site, "This link was already used or has expired."),
        Err(err) => {
            tracing::warn!("form confirm failed: {err}");
            thanks_page(
                &site,
                "Something went wrong on our side — please try again.",
            )
        }
    }
}

/// `POST /form/delete` — removes the entry behind the link.
pub async fn form_delete(State(state): State<AppState>, body: String) -> Response {
    let site = site_name(&state).await;
    let token = token_of(&body);
    match state.audience.delete_by_token(&token).await {
        Ok(true) => thanks_page(&site, "Your entry has been deleted."),
        Ok(false) => thanks_page(&site, "Nothing to delete — it is already gone."),
        Err(err) => {
            tracing::warn!("form delete failed: {err}");
            thanks_page(
                &site,
                "Something went wrong on our side — please try again.",
            )
        }
    }
}

fn token_of(body: &str) -> String {
    if body.len() > 1024 {
        return String::new();
    }
    super::comment_form::parse_form(body)
        .into_iter()
        .find(|(k, _)| k == "token")
        .map(|(_, v)| v)
        .unwrap_or_default()
}

async fn site_name(state: &AppState) -> String {
    state
        .options_service
        .site_identity()
        .await
        .map(|i| i.title)
        .ok()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "this site".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{email_ok, extra_fields};

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn extras_keep_other_fields_and_skip_reserved_ones() {
        let got = extra_fields(&pairs(&[
            ("form", "early-access"),
            ("mode", "contact"),
            ("website", ""),
            ("consent", "on"),
            ("name", "Ada"),
            ("email", "a@b.co"),
            ("message", "hi"),
            ("company", " Acme "),
            ("role", "CTO"),
            ("wants_contact", "yes"),
            ("company", "second ignored"),
        ]));
        assert_eq!(
            got,
            serde_json::json!({"company": "Acme", "role": "CTO", "wants_contact": "yes"})
        );
    }

    #[test]
    fn extras_are_capped_in_count_and_length() {
        let many: Vec<(String, String)> = (0..50)
            .map(|i| (format!("f{i}"), "x".repeat(5000)))
            .collect();
        let got = extra_fields(&many);
        let obj = got.as_object().unwrap();
        assert_eq!(obj.len(), 20);
        assert!(obj.values().all(|v| v.as_str().unwrap().len() == 1000));
        let long_key = extra_fields(&pairs(&[(&"k".repeat(200), "v")]));
        assert_eq!(
            long_key.as_object().unwrap().keys().next().unwrap().len(),
            60
        );
    }

    #[test]
    fn email_shapes() {
        assert!(email_ok("a@b.co"));
        assert!(email_ok("first.last+tag@sub.domain.example"));
        assert!(!email_ok("nope"));
        assert!(!email_ok("a@nodot"));
        assert!(!email_ok("a b@x.co"));
        assert!(!email_ok("@x.co"));
        assert!(!email_ok("a@x.co,b@y.co"));
        assert!(!email_ok("a@x.co;b@y.co"));
    }
}
