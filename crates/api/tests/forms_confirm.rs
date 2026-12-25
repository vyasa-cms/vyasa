//! A form that asks for confirmation: the entry is held out of the inbox
//! until its sender clicks the emailed link, can be deleted from the same
//! mail, and nothing is mailed to the owner before the click.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use serde_json::{json, Value};
use vyasa_testkit::{TestDb, TestServer};

const TOKEN: &str = "stp_test_token_for_forms_00002";

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    }
}

fn body(r: ureq::Response) -> String {
    use std::io::Read;
    let mut s = String::new();
    r.into_reader()
        .take(5_000_000)
        .read_to_string(&mut s)
        .unwrap();
    s
}

fn cookie_of(r: &ureq::Response, name: &str) -> Option<String> {
    r.all("set-cookie")
        .iter()
        .filter_map(|c| c.split(';').next())
        .find(|kv| kv.starts_with(name))
        .map(std::string::ToString::to_string)
}

async fn count(db: &TestDb, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

/// The tokens of a form's entries, oldest entry first.
async fn tokens(db: &TestDb, form: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT token FROM form_submissions WHERE form = $1 ORDER BY created_at, id")
        .bind(form)
        .fetch_all(db.pool())
        .await
        .unwrap()
}

/// A running site with one form, `trial`, that asks for confirmation.
async fn trial_site(db: &TestDb) -> TestServer {
    sqlx::query("INSERT INTO options (key, value) VALUES ('site_url', to_jsonb($1::text))")
        .bind("http://example.test")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO forms (id, name, slug, fields, confirm) VALUES (1, 'Trial', 'trial', $1, true)")
        .bind(json!([
            {"key": "email", "label": "Email", "kind": "email", "required": true},
            {"key": "company", "label": "Company <name>"},
            {"key": "terms", "label": "I agree", "kind": "consent", "required": true}
        ]))
        .execute(db.pool())
        .await
        .unwrap();
    TestServer::builder(common::BIN, db).start()
}

fn enter(base: &str, company: &str) {
    let sent = body(http(ureq::post(&format!("{base}/form")).send_string(
        &format!("form=trial&email=ada%40example.com&company={company}&terms=on&path=%2Fpricing"),
    )));
    assert!(sent.contains("Check your inbox"), "{sent}");
}

fn click(base: &str, action: &str, token: &str) -> String {
    body(http(
        ureq::post(&format!("{base}/form/{action}")).send_string(&format!("token={token}")),
    ))
}

/// Two entries of one address wait side by side: each link confirms or
/// deletes its own entry, with the answers it was sent with.
#[tokio::test]
async fn each_held_entry_keeps_its_own_confirmation_link() {
    let db = TestDb::new().await;
    let server = trial_site(&db).await;
    let base = server.base();
    for company in ["First", "Second", "Third"] {
        enter(base, company);
    }
    let held = tokens(&db, "trial").await;
    assert_eq!(held.len(), 3, "every entry stays held");

    let ok = click(base, "confirm", &held[0]);
    assert!(ok.contains("confirmed"), "{ok}");
    let gone = click(base, "delete", &held[1]);
    assert!(gone.contains("deleted"), "{gone}");

    let left: Vec<(String, bool)> = sqlx::query_as(
        "SELECT data->>'company', confirmed_at IS NOT NULL FROM form_submissions ORDER BY created_at, id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        left,
        [("First".to_owned(), true), ("Third".to_owned(), false)]
    );
}

/// Editing, disabling or deleting the form does not hide what a held entry
/// says from the person asked to confirm it.
#[tokio::test]
async fn the_pages_show_the_saved_answers_after_the_form_changed() {
    let db = TestDb::new().await;
    let server = trial_site(&db).await;
    let base = server.base();
    enter(base, "%3Cb%3EAcme%3C%2Fb%3E");
    let held = tokens(&db, "trial").await;
    let open = || {
        body(http(
            ureq::get(&format!("{base}/form/confirm?token={}", held[0])).call(),
        ))
    };

    // The company field is gone, another was added, and the form is off.
    sqlx::query("UPDATE forms SET enabled = false, fields = $1 WHERE slug = 'trial'")
        .bind(json!([
            {"key": "email", "label": "Work email", "kind": "email", "required": true},
            {"key": "phone_ok", "label": "Call me", "kind": "checkbox"}
        ]))
        .execute(db.pool())
        .await
        .unwrap();
    let page = open();
    for part in [
        "<dt>Work email</dt><dd>ada@example.com</dd>",
        "<dt>company</dt><dd>&lt;b&gt;Acme&lt;/b&gt;</dd>",
    ] {
        assert!(page.contains(part), "misses {part}: {page}");
    }
    assert!(!page.contains("Call me"), "never asked: {page}");

    sqlx::query("DELETE FROM forms WHERE slug = 'trial'")
        .execute(db.pool())
        .await
        .unwrap();
    let page = open();
    assert!(
        page.contains("<dt>email</dt><dd>ada@example.com</dd>"),
        "{page}"
    );
}

/// The mail says when its entry was sent, and the pages behind its links show
/// that entry's answers (escaped, never cached) until it is confirmed.
#[tokio::test]
async fn the_mail_names_the_time_and_the_pages_show_the_answers_of_their_entry() {
    let db = TestDb::new().await;
    let server = trial_site(&db).await;
    let base = server.base();
    enter(base, "%3Cb%3EAcme%3C%2Fb%3E+%26+Co");
    enter(base, "Other");
    let held = tokens(&db, "trial").await;
    assert_eq!(held.len(), 2);

    let sent_at: String = sqlx::query_scalar(
        "SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI') || ' UTC'
         FROM form_submissions WHERE token = $1",
    )
    .bind(&held[0])
    .fetch_one(db.pool())
    .await
    .unwrap();
    let mail: String = sqlx::query_scalar(
        "SELECT payload->>'body' FROM jobs
         WHERE payload->>'template' = 'form_confirm' AND payload->>'body' LIKE '%' || $1 || '%'",
    )
    .bind(&held[0])
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(mail.contains(&sent_at), "{sent_at}: {mail}");
    // Whoever fills in the form picks the recipient: no answers in the mail.
    assert!(
        !mail.contains("Acme") && !mail.contains("/pricing"),
        "{mail}"
    );

    let open = |action: &str, token: &str| {
        let r = http(ureq::get(&format!("{base}/form/{action}?token={token}")).call());
        assert_eq!(r.header("cache-control"), Some("no-store"), "{action}");
        body(r)
    };
    for action in ["confirm", "delete"] {
        let page = open(action, &held[0]);
        for part in [
            sent_at.as_str(),
            "/pricing",
            "ada@example.com",
            "Company &lt;name&gt;",
            "&lt;b&gt;Acme&lt;/b&gt; &amp; Co",
            "I agree",
            "yes",
            "<button",
        ] {
            assert!(page.contains(part), "{action} misses {part}: {page}");
        }
        assert!(!page.contains("<b>") && !page.contains("Other"), "{page}");
    }

    // A confirmed, an expired and an unknown entry are not shown.
    click(base, "confirm", &held[0]);
    sqlx::query(
        "UPDATE form_submissions SET created_at = now() - interval '8 days' WHERE token = $1",
    )
    .bind(&held[1])
    .execute(db.pool())
    .await
    .unwrap();
    for token in [held[0].as_str(), held[1].as_str(), "unknown"] {
        let page = open("confirm", token);
        assert!(page.contains("<button"), "{page}");
        assert!(!page.contains("ada@example.com"), "{page}");
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_confirming_form_holds_entries_until_the_link_is_clicked() {
    let db = TestDb::new().await;
    sqlx::query("INSERT INTO options (key, value) VALUES ('site_url', to_jsonb($1::text))")
        .bind("http://example.test")
        .execute(db.pool())
        .await
        .unwrap();
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SETUP_TOKEN", TOKEN)
        .start();
    let base = server.base();
    let claimed = http(
        ureq::post(format!("{base}/api/v1/setup/claim").as_str())
            .send_json(json!({"token": TOKEN})),
    );
    let setup_cookie = cookie_of(&claimed, "vy_setup").unwrap();
    let created = http(
        ureq::post(format!("{base}/api/v1/setup/account").as_str())
            .set("cookie", &setup_cookie)
            .send_json(json!({"email": "x@example.com", "password": "twelve-char-password"})),
    );
    let session = cookie_of(&created, "vy_session").unwrap();

    // Asking for confirmation without a required email field is refused.
    let bad = http(
        ureq::post(format!("{base}/api/v1/forms").as_str())
            .set("cookie", &session)
            .send_json(json!({"name": "No email", "confirm": true,
                "fields": [{"key": "name", "label": "Name"}]})),
    );
    assert_eq!(bad.status(), 400);

    let form: Value = serde_json::from_str(&body(http(
        ureq::post(format!("{base}/api/v1/forms").as_str())
            .set("cookie", &session)
            .send_json(json!({
                "name": "Early access", "confirm": true, "notify_email": "owner@example.com",
                "fields": [
                    {"key": "email", "label": "Email", "kind": "email", "required": true},
                    {"key": "talk", "label": "Talk to the team", "kind": "checkbox"}
                ]
            })),
    )))
    .unwrap();
    assert_eq!(form["confirm"], true);
    let fid = form["id"].as_i64().unwrap();

    // An entry held for more than a week cannot be confirmed, swept or not.
    sqlx::query(
        "INSERT INTO form_submissions (id, form, email, token, created_at)
         VALUES (1, 'early-access', 'old@example.com', 'oldtoken', now() - interval '8 days')",
    )
    .execute(db.pool())
    .await
    .unwrap();

    let sent = body(http(
        ureq::post(format!("{base}/form").as_str())
            .send_string("form=early-access&email=ada%40example.com&talk=on&path=%2Fplatform"),
    ));
    assert!(sent.contains("Check your inbox"), "{sent}");

    // Held: not in the inbox, the CSV or the unread count; no owner mail yet.
    let inbox = |base: &str, session: &str| -> Value {
        serde_json::from_str(&body(http(
            ureq::get(format!("{base}/api/v1/forms/{fid}/submissions").as_str())
                .set("cookie", session)
                .call(),
        )))
        .unwrap()
    };
    assert_eq!(inbox(base, &session).as_array().unwrap().len(), 0);
    // ...but the owner can ask for the held entries (this one and the old one).
    let held: Value = serde_json::from_str(&body(http(
        ureq::get(format!("{base}/api/v1/forms/{fid}/submissions?held=true").as_str())
            .set("cookie", &session)
            .call(),
    )))
    .unwrap();
    assert_eq!(held.as_array().unwrap().len(), 2, "{held}");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE kind = 'send_email' AND payload->>'template' = 'form_submission'"
        )
        .await,
        0
    );

    let stale = body(http(
        ureq::post(format!("{base}/form/confirm").as_str()).send_string("token=oldtoken"),
    ));
    assert!(stale.contains("expired"), "{stale}");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM form_submissions WHERE token = 'oldtoken' AND confirmed_at IS NOT NULL"
        )
        .await,
        0
    );
    let token: String =
        sqlx::query_scalar("SELECT token FROM form_submissions WHERE email = 'ada@example.com'")
            .fetch_one(db.pool())
            .await
            .unwrap();

    // The confirmation mail was queued to the sender with both links.
    let mail: Value = sqlx::query_scalar(
        "SELECT payload FROM jobs WHERE kind = 'send_email' AND payload->>'template' = 'form_confirm'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(mail["to"], "ada@example.com");
    let text = mail["body"].as_str().unwrap();
    assert!(
        text.contains(&format!("http://example.test/form/confirm?token={token}"))
            && text.contains(&format!("http://example.test/form/delete?token={token}")),
        "{text}"
    );

    // A mail scanner that opens both links changes nothing.
    for path in ["confirm", "delete"] {
        let page = body(http(
            ureq::get(format!("{base}/form/{path}?token={token}").as_str()).call(),
        ));
        assert!(page.contains("<button"), "{page}");
    }
    assert_eq!(inbox(base, &session).as_array().unwrap().len(), 0);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM form_submissions WHERE token = (SELECT token FROM form_submissions WHERE email = 'ada@example.com') AND confirmed_at IS NULL"
        )
        .await,
        1
    );

    let ok = body(http(
        ureq::post(format!("{base}/form/confirm").as_str()).send_string(&format!("token={token}")),
    ));
    assert!(ok.contains("confirmed"), "{ok}");
    let rows = inbox(base, &session);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["data"]["talk"], "on");
    let csv = body(http(
        ureq::get(format!("{base}/api/v1/forms/{fid}/submissions.csv").as_str())
            .set("cookie", &session)
            .call(),
    ));
    assert!(csv.contains("ada@example.com"), "{csv}");

    // A second click changes nothing; the owner is mailed once, and that
    // mail carries no answers and no address.
    let again = body(http(
        ureq::post(format!("{base}/form/confirm").as_str()).send_string(&format!("token={token}")),
    ));
    assert!(again.contains("already used"), "{again}");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE kind = 'send_email' AND payload->>'template' = 'form_confirmed_notice'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE payload->>'template' = 'form_submission'"
        )
        .await,
        0
    );
    let notice: Value = sqlx::query_scalar(
        "SELECT payload FROM jobs WHERE payload->>'template' = 'form_confirmed_notice'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let text = notice["body"].as_str().unwrap();
    assert!(!text.contains("ada@example.com"));
    assert!(text.contains("now has 1 confirmed entry"), "{text}");
    assert!(text.contains("/admin/forms"), "{text}");

    // A repeat submission is held next to the first one; an invalid address
    // and an empty one are refused and leave no row.
    for addr in ["bob%40example.com", "BOB%40Example.com"] {
        http(
            ureq::post(format!("{base}/form").as_str())
                .send_string(&format!("form=early-access&email={addr}&path=%2Fplatform")),
        );
    }
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM form_submissions WHERE lower(email) = 'bob@example.com'"
        )
        .await,
        2
    );
    // (The form endpoint allows five posts a minute per address, so the
    // invalid-address cases share one request.)
    let short = body(http(
        ureq::post(format!("{base}/form").as_str())
            .send_string("form=early-access&email=a%40b&path=%2Fplatform"),
    ));
    assert!(short.contains("must be an email address") || short.contains("doesn't look right"));
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM form_submissions WHERE email = 'a@b'"
        )
        .await,
        0
    );

    // A held entry can be deleted by its own link before it is confirmed;
    // the other entry of the same address stays.
    let bob_token: String =
        sqlx::query_scalar("SELECT token FROM form_submissions WHERE email = 'bob@example.com'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let held_gone = body(http(
        ureq::post(format!("{base}/form/delete").as_str())
            .send_string(&format!("token={bob_token}")),
    ));
    assert!(held_gone.contains("deleted"), "{held_gone}");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM form_submissions WHERE email = 'bob@example.com'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM form_submissions WHERE email = 'BOB@Example.com' AND confirmed_at IS NULL"
        )
        .await,
        1
    );

    // The delete link removes a confirmed entry.
    let gone = body(http(
        ureq::post(format!("{base}/form/delete").as_str()).send_string(&format!("token={token}")),
    ));
    assert!(gone.contains("deleted"), "{gone}");
    assert_eq!(inbox(base, &session).as_array().unwrap().len(), 0);

    // An optional email field before the required one does not decide where
    // the confirmation goes, and cannot be used to skip it.
    let two: Value = serde_json::from_str(&body(http(
        ureq::post(format!("{base}/api/v1/forms").as_str())
            .set("cookie", &session)
            .send_json(json!({
                "name": "Two emails", "confirm": true,
                "fields": [
                    {"key": "cc", "label": "CC", "kind": "email"},
                    {"key": "email", "label": "Email", "kind": "email", "required": true}
                ]
            })),
    )))
    .unwrap();
    assert_eq!(two["confirm"], true);
    http(
        ureq::post(format!("{base}/form").as_str())
            .send_string("form=two-emails&cc=spy%40example.com&email=eve%40example.com&path=%2Fx"),
    );
    let to: String = sqlx::query_scalar(
        "SELECT payload->>'to' FROM jobs WHERE payload->>'template' = 'form_confirm' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(to, "eve@example.com");
    let list: Value = serde_json::from_str(&body(http(
        ureq::get(format!("{base}/api/v1/forms").as_str())
            .set("cookie", &session)
            .call(),
    )))
    .unwrap();
    assert!(
        list.as_array().unwrap().iter().all(|f| f["unread"] == 0),
        "held entries are not counted unread: {list}"
    );
}

#[tokio::test]
async fn a_consent_field_must_be_given_and_is_stored_with_its_time() {
    let db = TestDb::new().await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SETUP_TOKEN", TOKEN)
        .start();
    let base = server.base();
    let claimed = http(
        ureq::post(format!("{base}/api/v1/setup/claim").as_str())
            .send_json(json!({"token": TOKEN})),
    );
    let setup_cookie = cookie_of(&claimed, "vy_setup").unwrap();
    let created = http(
        ureq::post(format!("{base}/api/v1/setup/account").as_str())
            .set("cookie", &setup_cookie)
            .send_json(json!({"email": "x@example.com", "password": "twelve-char-password"})),
    );
    let session = cookie_of(&created, "vy_session").unwrap();

    // A consent field that is not required, or links somewhere odd, is refused.
    for field in [
        json!({"key": "ok", "label": "I agree", "kind": "consent"}),
        json!({"key": "ok", "label": "I agree", "kind": "consent", "required": true,
               "options": ["javascript:alert(1)"]}),
    ] {
        let bad = http(
            ureq::post(format!("{base}/api/v1/forms").as_str())
                .set("cookie", &session)
                .send_json(json!({"name": "Bad", "fields": [field]})),
        );
        assert_eq!(bad.status(), 400);
    }
    let made = http(
        ureq::post(format!("{base}/api/v1/forms").as_str())
            .set("cookie", &session)
            .send_json(json!({"name": "Signup", "fields": [
                {"key": "email", "label": "Email", "kind": "email", "required": true},
                {"key": "ok", "label": "I agree", "kind": "consent", "required": true,
                 "options": ["/privacy"]}
            ]})),
    );
    assert_eq!(made.status(), 201);

    // Without the box ticked the entry is refused; with it, stored with the time.
    let refused = body(http(
        ureq::post(format!("{base}/form").as_str())
            .send_string("form=signup&email=a%40example.com&path=%2F"),
    ));
    assert!(refused.contains("is required"), "{refused}");
    assert_eq!(count(&db, "SELECT count(*) FROM form_submissions").await, 0);
    http(
        ureq::post(format!("{base}/form").as_str())
            .send_string("form=signup&email=a%40example.com&ok=yes&path=%2F"),
    );
    let data: Value = sqlx::query_scalar("SELECT data FROM form_submissions")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(data["ok"], "yes");
    assert!(
        data["ok_consent_at"].as_str().unwrap().contains('T'),
        "{data}"
    );
}

/// The early-access form of the website theme (design/website-theme-spec.md, gap 10): company, role
/// (select), use case, consent with a privacy link, "talk to the team", double opt-in and a CSV.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn the_early_access_form_collects_confirms_and_exports() {
    let db = TestDb::new().await;
    sqlx::query("INSERT INTO options (key, value) VALUES ('site_url', to_jsonb($1::text))")
        .bind("http://example.test")
        .execute(db.pool())
        .await
        .unwrap();
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SETUP_TOKEN", TOKEN)
        .start();
    let base = server.base();
    let claimed = http(
        ureq::post(format!("{base}/api/v1/setup/claim").as_str())
            .send_json(json!({"token": TOKEN})),
    );
    let setup_cookie = cookie_of(&claimed, "vy_setup").unwrap();
    let created = http(
        ureq::post(format!("{base}/api/v1/setup/account").as_str())
            .set("cookie", &setup_cookie)
            .send_json(json!({"email": "x@example.com", "password": "twelve-char-password"})),
    );
    let session = cookie_of(&created, "vy_session").unwrap();
    let made: Value = serde_json::from_str(&body(http(
        ureq::post(format!("{base}/api/v1/forms").as_str())
            .set("cookie", &session)
            .send_json(json!({
                "name": "Early access", "confirm": true, "notify_email": "owner@example.com",
                "fields": [
                    {"key": "name", "label": "Name", "required": true},
                    {"key": "email", "label": "Work email", "kind": "email", "required": true},
                    {"key": "company", "label": "Company", "required": true},
                    {"key": "role", "label": "Role", "kind": "select", "required": true,
                     "options": ["Data engineer", "Platform engineer", "Analyst", "Other"]},
                    {"key": "use_case", "label": "Use case", "kind": "textarea"},
                    {"key": "wants_contact", "label": "Talk to the team", "kind": "checkbox"},
                    {"key": "consent", "label": "I agree to be contacted", "kind": "consent",
                     "required": true, "options": ["/privacy"]}
                ]
            })),
    )))
    .unwrap();
    let fid = made["id"].as_i64().unwrap();

    // A role that is not offered is refused; a complete entry is held, then confirmed.
    let refused = body(http(ureq::post(format!("{base}/form").as_str()).send_string(
        "form=early-access&name=Ada&email=ada%40corp.example&company=Corp&role=Wizard&consent=yes&path=%2Fplatform",
    )));
    assert!(refused.contains("one of the offered choices"), "{refused}");
    let sent = body(http(ureq::post(format!("{base}/form").as_str()).send_string(
        "form=early-access&name=Ada&email=ada%40corp.example&company=Corp&role=Analyst&use_case=Fast+SQL&wants_contact=yes&consent=yes&path=%2Fplatform",
    )));
    assert!(sent.contains("Check your inbox"), "{sent}");
    let token: String = sqlx::query_scalar("SELECT token FROM form_submissions")
        .fetch_one(db.pool())
        .await
        .unwrap();
    http(
        ureq::post(format!("{base}/form/confirm").as_str()).send_string(&format!("token={token}")),
    );

    // The CSV has one column per field plus when the consent was given.
    let csv = body(http(
        ureq::get(format!("{base}/api/v1/forms/{fid}/submissions.csv").as_str())
            .set("cookie", &session)
            .call(),
    ));
    let mut lines = csv.lines();
    assert_eq!(
        lines.next().unwrap(),
        r#"received,page,"Name","Work email","Company","Role","Use case","Talk to the team","I agree to be contacted","I agree to be contacted (given at)""#
    );
    let row = lines.next().unwrap();
    assert!(
        row.contains(
            r#","/platform","Ada","ada@corp.example","Corp","Analyst","Fast SQL","yes","yes","20"#
        ),
        "{row}"
    );
    assert!(lines.next().is_none(), "one confirmed entry: {csv}");
}

/// One address gets at most three confirmation mails an hour from forms: a fourth
/// entry for it answers as usual and sends and stores nothing. A form without confirmation refuses
/// an email field holding a list, and a field key that would overwrite a consent time is refused.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn confirmation_mails_are_capped_per_address_and_every_email_field_is_one_address() {
    let db = TestDb::new().await;
    sqlx::query("INSERT INTO options (key, value) VALUES ('site_url', to_jsonb($1::text))")
        .bind("http://example.test")
        .execute(db.pool())
        .await
        .unwrap();
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SETUP_TOKEN", TOKEN)
        .start();
    let base = server.base();
    let claimed = http(
        ureq::post(format!("{base}/api/v1/setup/claim").as_str())
            .send_json(json!({"token": TOKEN})),
    );
    let setup_cookie = cookie_of(&claimed, "vy_setup").unwrap();
    let created = http(
        ureq::post(format!("{base}/api/v1/setup/account").as_str())
            .set("cookie", &setup_cookie)
            .send_json(json!({"email": "x@example.com", "password": "twelve-char-password"})),
    );
    let session = cookie_of(&created, "vy_session").unwrap();
    let make = |payload: Value| {
        http(
            ureq::post(format!("{base}/api/v1/forms").as_str())
                .set("cookie", &session)
                .send_json(payload),
        )
        .status()
    };

    let shadow = make(json!({"name": "Shadow", "fields": [
        {"key": "ok", "label": "I agree", "kind": "consent", "required": true},
        {"key": "ok_consent_at", "label": "When", "kind": "text"}
    ]}));
    assert_eq!(shadow, 400);
    assert_eq!(
        make(json!({"name": "Waitlist", "confirm": true, "fields": [
            {"key": "email", "label": "Email", "kind": "email", "required": true}
        ]})),
        201
    );
    assert_eq!(
        make(json!({"name": "Contact", "fields": [
            {"key": "email", "label": "Email", "kind": "email"}
        ]})),
        201
    );

    // Four entries for one address (the per-IP form limit is five a minute): three mails.
    let mails = || async {
        count(
            &db,
            "SELECT count(*) FROM jobs WHERE kind = 'send_email' AND payload->>'template' = 'form_confirm'",
        )
        .await
    };
    for _ in 0..3 {
        let sent = body(http(
            ureq::post(format!("{base}/form").as_str())
                .send_string("form=waitlist&email=ada%40example.com&path=%2F"),
        ));
        assert!(sent.contains("Check your inbox"), "{sent}");
    }
    assert_eq!(mails().await, 3);
    let tokens_before = tokens(&db, "waitlist").await;
    assert_eq!(tokens_before.len(), 3);
    let fourth = body(http(
        ureq::post(format!("{base}/form").as_str())
            .send_string("form=waitlist&email=ADA%40example.com&path=%2F"),
    ));
    assert!(fourth.contains("Check your inbox"), "{fourth}");
    assert_eq!(mails().await, 3, "a fourth mail went out");
    // The held entries and the links in their mails are left as they were.
    assert_eq!(tokens(&db, "waitlist").await, tokens_before);

    // Without confirmation an email field still holds one address, not a list.
    let list = body(http(
        ureq::post(format!("{base}/form").as_str())
            .send_string("form=contact&email=a%40x.co%2Cb%40y.co&path=%2F"),
    ));
    assert!(list.contains("must be an email address"), "{list}");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM form_submissions WHERE form = 'contact'"
        )
        .await,
        0
    );
}
