//! `POST /form` — the handler behind `signup-form` sections and
//! defined forms: a confirmation page without JavaScript, JSON for the
//! site theme's script.
//!
//! Same discipline as the comment form: a plain urlencoded body (the
//! site runs `script-src 'self'`), a size cap, a honeypot that answers
//! bots with the same page a person gets, and a themed-enough
//! confirmation page instead of a redirect into nothing.
//!
//! A request that sends `Accept: application/json` (the site theme's
//! script) gets the same outcome as JSON instead of the page:
//! `{ok, message, field_errors}` with 200, 422 (a wrong or missing
//! answer; `field_errors` maps the input's `name` to its problem), 413,
//! 429 (the rate limiter, [`rate_limited_json`]), 500 or 503. The page
//! stays the answer for everything else, the no-JavaScript fallback.
//!
//! `mode=newsletter` starts double opt-in: the address is stored
//! pending and a confirm link goes out; nothing is "subscribed" until
//! the click. `mode=contact` (anything else) lands in the submissions
//! inbox.

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};

use crate::forms::Refusal;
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

/// Whether the request asked for JSON: `application/json` among the
/// media types of its `Accept` header (case ignored), unless its weight
/// is `q=0`, an explicit "not JSON". `*/*` alone is not a request for
/// JSON: a browser posting the form without the script sends it.
pub(crate) fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|range| {
            let mut parts = range.split(';');
            let media = parts.next().unwrap_or_default();
            media.trim().eq_ignore_ascii_case("application/json")
                && !parts.any(|param| {
                    param.split_once('=').is_some_and(|(k, v)| {
                        k.trim().eq_ignore_ascii_case("q")
                            && v.trim().parse::<f32>().is_ok_and(|q| q == 0.0)
                    })
                })
        })
}

/// The JSON answer of a rate-limited `POST /form` that asked for JSON.
pub(crate) fn rate_limited_json() -> Response {
    let mut response = Outcome::refused(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many submissions from your address — wait a minute and try again.",
    )
    .json();
    response.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("60"),
    );
    response
}

/// What one submission came to, before it is written as a page or JSON.
struct Outcome {
    status: StatusCode,
    /// The text of the JSON answer.
    message: String,
    /// The heading of the page.
    page: String,
    /// Input name and its problem, for a 422.
    field_errors: Vec<(String, String)>,
}

impl Outcome {
    /// Accepted; `message` is the success text.
    fn ok(message: &str) -> Self {
        Self {
            status: StatusCode::OK,
            message: message.to_owned(),
            page: message.to_owned(),
            field_errors: Vec::new(),
        }
    }

    /// A wrong or missing answer. `problem` has no final period; `field`
    /// is the input's name when the problem belongs to one.
    fn invalid(field: Option<&str>, problem: &str) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: format!("{problem}."),
            page: format!("{problem} — go back and try again."),
            field_errors: field
                .map(|f| vec![(f.to_owned(), format!("{problem}."))])
                .unwrap_or_default(),
        }
    }

    /// Refused for a reason that is not the visitor's answers.
    fn refused(status: StatusCode, message: &str) -> Self {
        Self {
            status,
            message: message.to_owned(),
            page: message.to_owned(),
            field_errors: Vec::new(),
        }
    }

    /// Something failed on the server's side.
    fn server_error() -> Self {
        Self::refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong on our side — please try again.",
        )
    }

    /// `{ok, message, field_errors}` with the outcome's status.
    fn json(self) -> Response {
        let field_errors: serde_json::Map<String, serde_json::Value> = self
            .field_errors
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        (
            self.status,
            [(header::CACHE_CONTROL, "no-store")],
            axum::Json(serde_json::json!({
                "ok": self.status.is_success(),
                "message": self.message,
                "field_errors": field_errors,
            })),
        )
            .into_response()
    }

    /// JSON when the request asked for it, else the page. The page keeps
    /// answering 200 whatever the outcome, as it always has.
    fn answer(self, json: bool, site: &str) -> Response {
        if json {
            self.json()
        } else {
            thanks_page(site, &self.page)
        }
    }
}

/// Handles one submission.
pub async fn submit(State(state): State<AppState>, headers: HeaderMap, body: String) -> Response {
    let json = wants_json(&headers);
    if body.len() > MAX_BODY_BYTES {
        if json {
            return Outcome::refused(StatusCode::PAYLOAD_TOO_LARGE, "The form is too large.")
                .json();
        }
        return (StatusCode::PAYLOAD_TOO_LARGE, "form too large").into_response();
    }
    let site = site_title(&state).await;
    handle(&state, &site, &body).await.answer(json, &site)
}

/// The site's title for the page, or "this site".
async fn site_title(state: &AppState) -> String {
    state
        .options_service
        .site_identity()
        .await
        .map(|i| i.title)
        .ok()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "this site".to_owned())
}

/// Checks and stores one submission.
async fn handle(state: &AppState, site: &str, body: &str) -> Outcome {
    let fields = super::comment_form::parse_form(body);
    let get = |name: &str| {
        fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    };
    // Honeypot: a filled `website` gets the success page and no row —
    // a bot that cannot tell it failed does not adapt.
    if !get("website").is_empty() {
        return Outcome::ok("Thanks!");
    }
    // A defined form: its own fields, its own message. Checked before the
    // email test, since a defined form may not have an email field at all.
    let form_slug = get("form");
    if !form_slug.is_empty() {
        if let Some(def) = crate::forms::by_slug(state, &form_slug).await {
            let path: String = get("path").chars().take(200).collect();
            return match crate::forms::accept(state, &def, &fields, &path).await {
                Ok(msg) => Outcome::ok(&msg),
                Err(Refusal::Field { key, message }) => Outcome::invalid(Some(&key), &message),
                Err(Refusal::Store(err)) => {
                    tracing::warn!("form submission failed: {err}");
                    Outcome::server_error()
                }
            };
        }
    }
    let email = get("email");
    if !email_ok(&email) {
        return Outcome::invalid(Some("email"), "That email address doesn't look right");
    }
    let mode = get("mode");
    let name: String = get("name").chars().take(120).collect();

    if mode == "newsletter" {
        return subscribe(state, site, &email).await;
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
        Ok(_) => Outcome::ok("Thanks — your message has been received."),
        Err(err) => {
            tracing::warn!("form submission failed: {err}");
            Outcome::server_error()
        }
    }
}

/// Stores a pending subscriber and sends the confirm link. Without a
/// configured site URL there is no clickable link to send, so the form
/// says so instead of pretending.
const NOT_SET_UP: &str = "Subscriptions aren't set up yet.";

async fn subscribe(state: &AppState, site: &str, email: &str) -> Outcome {
    use rand::Rng as _;
    let Ok(base) = state.options_service.site_url().await else {
        return Outcome::refused(StatusCode::SERVICE_UNAVAILABLE, NOT_SET_UP);
    };
    if base.is_empty() {
        return Outcome::refused(StatusCode::SERVICE_UNAVAILABLE, NOT_SET_UP);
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
            return Outcome::server_error();
        }
    };
    if row.status == "confirmed" {
        return Outcome::ok("You're already subscribed — nothing to do.");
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
            Outcome::ok("Check your inbox to confirm your subscription.")
        }
        Err(err) => {
            tracing::warn!("confirm email failed: {err}");
            Outcome::server_error()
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
    let site = site_title(state).await;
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

/// The entry behind a mailed link, as HTML for its page: when and where it
/// was sent and what it says. Empty for a token that can confirm nothing
/// (unknown, used, expired) and when the lookup fails; the page then shows
/// only its button.
async fn entry_details(state: &AppState, token: &str) -> String {
    if token.is_empty() || token.len() > 100 {
        return String::new();
    }
    let row = match state
        .audience
        .held_submission(token, crate::forms::PENDING_DAYS)
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return String::new(),
        Err(err) => {
            tracing::warn!("held form entry not read: {err}");
            return String::new();
        }
    };
    let mut lines = vec![
        ("Sent".to_owned(), crate::forms::entry_time(row.created_at)),
        ("Page".to_owned(), row.path),
    ];
    let fields: Vec<crate::forms::Field> = crate::forms::any_by_slug(state, &row.form)
        .await
        .and_then(|form| serde_json::from_value(form.fields).ok())
        .unwrap_or_default();
    lines.extend(saved_answers(&fields, &row.data));
    let mut html = String::from("<dl>");
    for (label, answer) in lines.iter().filter(|(_, answer)| !answer.is_empty()) {
        html.push_str("<dt>");
        html.push_str(&esc(label));
        html.push_str("</dt><dd>");
        html.push_str(&esc(answer));
        html.push_str("</dd>");
    }
    html.push_str("</dl>");
    html
}

/// What an entry says, as (label, answer). The saved answers decide what is
/// listed; the form as it is now only gives them labels and an order. An
/// answer whose field has since been removed or renamed (or whose form is
/// gone) follows under its saved key, and a field added later is left out:
/// the sender never answered it.
fn saved_answers(
    fields: &[crate::forms::Field],
    data: &serde_json::Value,
) -> Vec<(String, String)> {
    let Some(saved) = data.as_object() else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let mut listed = std::collections::HashSet::new();
    for f in fields {
        let Some(given) = saved.get(&f.key).and_then(|v| v.as_str()) else {
            continue;
        };
        let answer = match (f.kind.as_str(), given) {
            ("checkbox" | "consent", "") => "no",
            ("checkbox" | "consent", _) => "yes",
            (_, text) => text,
        };
        lines.push((f.label.clone(), answer.to_owned()));
        listed.insert(f.key.clone());
        if f.kind == "consent" {
            // The time the consent was given, stored next to it.
            listed.insert(format!("{}_consent_at", f.key));
        }
    }
    for (key, value) in saved.iter().filter(|(key, _)| !listed.contains(*key)) {
        if let Some(text) = value.as_str() {
            lines.push((key.clone(), text.to_owned()));
        }
    }
    lines
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A page with the entry and one button. The link in the mail only opens
/// this page; the change happens on the POST, so a mail scanner that fetches
/// every link can neither confirm nor delete anyone's entry. Never cached:
/// it shows what a person wrote.
async fn action_page(
    state: &AppState,
    heading: &str,
    button: &str,
    action: &str,
    token: &str,
) -> Response {
    let site = site_name(state).await;
    let details = entry_details(state, token).await;
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\"><title>{}</title>\
         <style>body{{font-family:system-ui,sans-serif;display:grid;place-items:center;\
         min-height:100vh;margin:0;background:#fafaf9;color:#1c1917}}\
         main{{max-width:26rem;padding:2rem;text-align:center}}\
         dl{{text-align:left;overflow-wrap:anywhere}}dt{{font-weight:600}}\
         dd{{margin:0 0 .6rem;white-space:pre-wrap}}\
         button{{font:inherit;padding:.6rem 1.2rem;cursor:pointer}}</style></head><body><main>\
         <h1 style=\"font-size:1.2rem\">{}</h1>{details}\
         <form method=\"post\" action=\"{action}\">\
         <input type=\"hidden\" name=\"token\" value=\"{}\">\
         <button type=\"submit\">{}</button></form></main></body></html>",
        esc(&site),
        esc(heading),
        esc(token),
        esc(button)
    );
    ([(header::CACHE_CONTROL, "no-store")], Html(page)).into_response()
}

/// `GET /form/confirm?token=` — shows the entry and the confirm button;
/// changes nothing.
pub async fn form_confirm_page(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
) -> Response {
    action_page(&state, "Confirm your entry", "Confirm", "confirm", &q.token).await
}

/// `GET /form/delete?token=` — shows the entry and the delete button;
/// changes nothing.
pub async fn form_delete_page(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
) -> Response {
    action_page(
        &state,
        "Delete your entry?",
        "Delete my entry",
        "delete",
        &q.token,
    )
    .await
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
    use super::{email_ok, extra_fields, saved_answers, wants_json, Outcome};
    use axum::http::{header, HeaderMap, HeaderValue, StatusCode};

    fn accept(values: &[&'static str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append(header::ACCEPT, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn json_is_asked_for_only_by_name() {
        assert!(wants_json(&accept(&["application/json"])));
        assert!(wants_json(&accept(&["text/html, Application/JSON;q=0.9"])));
        assert!(wants_json(&accept(&["text/html", "application/json"])));
        assert!(!wants_json(&accept(&[])));
        assert!(!wants_json(&accept(&["*/*"])));
        assert!(!wants_json(&accept(&[
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
        ])));
        assert!(!wants_json(&accept(&["application/jsonp"])));
        assert!(!wants_json(&accept(&["application/json;q=0"])));
        assert!(!wants_json(&accept(&[
            "text/html, application/json; Q=0.000"
        ])));
        assert!(wants_json(&accept(&["application/json;q=0.1"])));
    }

    #[test]
    fn saved_answers_outlive_the_fields_they_were_given_to() {
        let fields: Vec<crate::forms::Field> = serde_json::from_value(serde_json::json!([
            {"key": "terms", "label": "I agree", "kind": "consent"},
            {"key": "news", "label": "Newsletter", "kind": "checkbox"},
            {"key": "email", "label": "Work email", "kind": "email"},
            {"key": "added", "label": "Added later", "kind": "checkbox"}
        ]))
        .expect("fields");
        let data = serde_json::json!({
            "email": "ada@example.com", "terms": "on", "news": "",
            "terms_consent_at": "2026-12-25T00:00:00Z", "company": "Acme"
        });
        let own = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(l, a)| ((*l).to_owned(), (*a).to_owned()))
                .collect()
        };
        assert_eq!(
            saved_answers(&fields, &data),
            own(&[
                ("I agree", "yes"),
                ("Newsletter", "no"),
                ("Work email", "ada@example.com"),
                ("company", "Acme"),
            ])
        );
        // Without the form every saved value is still listed.
        assert_eq!(saved_answers(&[], &data).len(), 5);
        assert!(saved_answers(&fields, &serde_json::Value::Null).is_empty());
    }

    async fn json_of(outcome: Outcome) -> (StatusCode, serde_json::Value) {
        let response = outcome.json();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn outcomes_as_json() {
        let (status, v) = json_of(Outcome::invalid(
            Some("email"),
            "That email address doesn't look right",
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            v,
            serde_json::json!({
                "ok": false,
                "message": "That email address doesn't look right.",
                "field_errors": {"email": "That email address doesn't look right."}
            })
        );
        let (status, v) = json_of(Outcome::ok("Thanks!")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            v,
            serde_json::json!({"ok": true, "message": "Thanks!", "field_errors": {}})
        );
        let (status, v) = json_of(Outcome::server_error()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(v["ok"], false);
    }

    #[test]
    fn the_generic_refusal_keeps_its_old_wording() {
        let o = Outcome::invalid(Some("email"), "That email address doesn't look right");
        assert_eq!(
            o.page,
            "That email address doesn't look right — go back and try again."
        );
    }

    /// A defined form's refusal used to start with the internal error
    /// label (`validation failed: Topic is required — ...`); it no longer
    /// shows that label to the visitor.
    #[test]
    fn a_defined_forms_refusal_drops_the_validation_label() {
        let o = Outcome::invalid(Some("topic"), "Topic is required");
        assert_eq!(o.page, "Topic is required — go back and try again.");
        assert!(!o.page.contains("validation failed"));
    }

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
