//! `newsroom_notice` worker: tells the administrators that the agent
//! newsroom stopped working on a post.
//!
//! It only queues mail; the `send_email` worker delivers it. All mails of
//! one notice are queued together, so a failed insert leaves nothing behind
//! for the retry to repeat. A job that loses its claim after the insert can
//! still repeat the whole notice.

use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use vyasa_core::notify::EmailService;
use vyasa_core::OptionsService;
use vyasa_db::repo::{NewsroomAssignmentsRepo, OptionsRepo, UsersRepo};

#[derive(Deserialize)]
struct Payload {
    assignment_id: i64,
}

/// Queues the mails for one stopped assignment.
///
/// An assignment that is gone or not stopped needs no notice; the job is
/// done then.
///
/// # Errors
/// When the payload cannot be read, no administrator can be reached, or on
/// database failure. The queue retries, and the job ends as dead, where it
/// can be seen, rather than as done.
pub async fn handle(pool: &PgPool, payload: serde_json::Value) -> Result<(), String> {
    let Payload { assignment_id: id } =
        serde_json::from_value(payload).map_err(|e| format!("bad newsroom notice payload: {e}"))?;
    let row = NewsroomAssignmentsRepo::new(pool.clone())
        .get(id)
        .await
        .map_err(|e| e.to_string())?;
    let Some((row, stop)) = row.and_then(|r| r.stop_reason.clone().map(|stop| (r, stop))) else {
        tracing::info!(assignment_id = id, "newsroom notice: nothing to tell");
        return Ok(());
    };

    let admins = UsersRepo::new(pool.clone())
        .admin_emails()
        .await
        .map_err(|e| e.to_string())?;
    if admins.is_empty() {
        return Err("no active administrator with a confirmed address to tell".into());
    }
    let to: Vec<&str> = admins.iter().map(String::as_str).collect();

    let site = OptionsService::new(OptionsRepo::new(pool.clone()))
        .site_identity()
        .await
        .map_err(|e| e.to_string())?
        .title;
    let site = one_line(&site);
    let (reason, next) = explain(&stop);
    let ctx = json!({
        "site": if site.is_empty() { "Vyasa" } else { site.as_str() },
        "topic": one_line(&row.topic),
        "reason": reason,
        "next": next,
        "cost": dollars(row.spent_micros),
    });
    EmailService::new(pool.clone())
        .queue_all(&to, "newsroom_stopped", &ctx)
        .await
        .map_err(|e| e.to_string())
}

/// Why it stopped and what a person can do, for a stored stop reason.
fn explain(stop: &str) -> (&'static str, &'static str) {
    match stop {
        "topic" => (
            "This topic is for a person, not for the agents.",
            "If the site should cover it, a person has to write the post.",
        ),
        "fact-check" => (
            "The draft failed its fact-check and no revision was left.",
            "Check the sources before anyone writes about this topic.",
        ),
        "cost" => (
            "The cost limit for one post was reached.",
            "Before you assign the topic again, check the limit in the newsroom settings.",
        ),
        "agent-failed" => (
            "An agent failed too often, or was lost while it worked.",
            "Check the server log and the AI provider before you assign the topic again.",
        ),
        // The newsroom queues no notice for this one.
        "rejected" => ("The draft was turned down.", "Nothing needs to be done."),
        _ => (
            "The agents gave no reason that this version of Vyasa knows.",
            "Check the server log.",
        ),
    }
}

/// Topics can come from a feed. A line break in one could pass for a line
/// of our own, and one in the site title would cut the subject. Characters
/// that hide or reorder text are dropped; the two joiners (U+200C, U+200D)
/// stay, because some scripts and emoji need them.
fn one_line(text: &str) -> String {
    let hidden = |c: char| {
        matches!(c, '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
    };
    text.replace(hidden, "")
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Millionths of a US dollar as dollars and cents, rounded up so that a
/// small cost does not read as none.
fn dollars(micros: i64) -> String {
    let cents = micros.max(0).unsigned_abs().div_ceil(10_000);
    format!("{}.{:02}", cents / 100, cents % 100)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{dollars, explain, handle, one_line};
    use serde_json::{json, Value};
    use sqlx::PgPool;
    use vyasa_db::repo::{AssignmentWrite, NewsroomAssignmentsRepo, OptionsRepo, STOP_REASONS};
    use vyasa_testkit::TestDb;

    async fn assignment(pool: &PgPool, stop_reason: Option<&'static str>) {
        let new = AssignmentWrite {
            topic: "A topic\nReason: none".into(),
            state: if stop_reason.is_some() {
                "stopped"
            } else {
                "assigned"
            },
            stop_reason,
            round: 1,
            draft_hash: None,
            checked_hash: None,
            released_hash: None,
            released_by: None,
            spent_micros: 120_001,
            doc: json!({}),
        };
        NewsroomAssignmentsRepo::new(pool.clone())
            .insert(1, &new, false)
            .await
            .unwrap();
    }

    async fn user(pool: &PgPool, id: i64, name: &str, role: &str, confirmed: bool, active: bool) {
        sqlx::query(
            "INSERT INTO users (id, email, username, display_name, role, email_verified_at, suspended_at)
             VALUES ($1, $2 || '@example.com', $2, $2, $3,
                     CASE WHEN $4 THEN now() END, CASE WHEN $5 THEN NULL ELSE now() END)",
        )
        .bind(id)
        .bind(name)
        .bind(role)
        .bind(confirmed)
        .bind(active)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn mails(pool: &PgPool) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT payload FROM jobs WHERE kind = 'send_email' ORDER BY payload->>'to'",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn every_reachable_administrator_gets_one_mail() {
        let db = TestDb::new().await;
        let pool = db.pool();
        sqlx::query("DELETE FROM users")
            .execute(pool)
            .await
            .unwrap();
        user(pool, 1, "ada", "admin", true, true).await;
        user(pool, 2, "bea", "admin", true, true).await;
        user(pool, 3, "unconfirmed", "admin", false, true).await;
        user(pool, 4, "suspended", "admin", true, false).await;
        user(pool, 5, "editor", "editor", true, true).await;
        assignment(pool, Some("cost")).await;
        OptionsRepo::new(pool.clone())
            .set("site_title", &json!("Club\nBcc: x"))
            .await
            .unwrap();

        handle(pool, json!({ "assignment_id": 1 })).await.unwrap();

        let mails = mails(pool).await;
        let to: Vec<_> = mails.iter().map(|m| m["to"].as_str().unwrap()).collect();
        assert_eq!(to, ["ada@example.com", "bea@example.com"]);
        let body = mails[0]["body"].as_str().unwrap();
        assert!(body.contains("Topic: A topic Reason: none\n"), "{body}");
        assert!(
            body.contains("Reason: The cost limit for one post was reached."),
            "{body}"
        );
        assert!(body.contains("$0.13"), "{body}");
        assert_eq!(
            mails[0]["subject"],
            "Club Bcc: x: the agent newsroom stopped working on a post"
        );
        assert_eq!(mails[0]["template"], "newsroom_stopped");
    }

    #[tokio::test]
    async fn with_nobody_to_tell_the_job_fails() {
        let db = TestDb::new().await;
        sqlx::query("DELETE FROM users")
            .execute(db.pool())
            .await
            .unwrap();
        assignment(db.pool(), Some("cost")).await;
        let err = handle(db.pool(), json!({ "assignment_id": 1 }))
            .await
            .unwrap_err();
        assert!(err.contains("no active administrator"), "{err}");
    }

    #[tokio::test]
    async fn an_assignment_that_is_gone_or_goes_on_needs_no_mail() {
        let db = TestDb::new().await;
        sqlx::query("DELETE FROM users")
            .execute(db.pool())
            .await
            .unwrap();
        user(db.pool(), 1, "ada", "admin", true, true).await;
        assignment(db.pool(), None).await;
        for id in [1, 2] {
            handle(db.pool(), json!({ "assignment_id": id }))
                .await
                .unwrap();
        }
        assert!(mails(db.pool()).await.is_empty());
        assert!(handle(db.pool(), json!({})).await.is_err());
    }

    #[test]
    fn every_stop_reason_has_its_own_words() {
        for reason in STOP_REASONS {
            assert_ne!(explain(reason), explain("something new"), "{reason}");
        }
    }

    #[test]
    fn text_from_outside_stays_on_one_line() {
        assert_eq!(one_line(" a\r\nb\u{2028}c\u{0}d "), "a b c d");
        assert_eq!(one_line("a\u{202E}b\u{200B}c\u{200D}d"), "abc\u{200D}d");
    }

    #[test]
    fn a_small_cost_does_not_read_as_none() {
        assert_eq!(dollars(0), "0.00");
        assert_eq!(dollars(1), "0.01");
        assert_eq!(dollars(1_230_000), "1.23");
    }
}
