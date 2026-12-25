//! The administration assistant as a job: one request in plain words becomes
//! one agent run and then a plan that waits for its owner, a question, a
//! refusal, or nothing to do. Nothing here changes the site.
//!
//! The request is kept in the plan's row and nowhere else: no error and no
//! trace of this module holds it.

use std::time::Duration;

use serde_json::json;
use vyasa_ai::admin::{AdminOutcome, AdminRequest};
use vyasa_ai::harness::sarathi::ERROR_SOURCE;
use vyasa_common::AppError;
use vyasa_core::ai_models::ModelKind;
use vyasa_db::models::UserRow;
use vyasa_db::repo::admin_plans::ANSWER_MINUTES;
use vyasa_db::repo::{AdminPlanEnd, AdminPlanRow, AdminPlansRepo};

use super::host::Host;
use super::run::{prepare, to_json, Prepared, Question};
use crate::error::{ApiError, ApiResult};
use crate::middleware::auth::CurrentUser;
use crate::middleware::Principal;
use crate::state::AppState;
use crate::{ai_registry, policy};

/// The job kind.
pub const JOB_KIND: &str = "ai_admin_plan";

/// How long one run may take. After it nobody waits for the answer any more,
/// and each further turn of the model costs money.
const RUN_LIMIT: Duration = Duration::from_mins(20);
// The sweep must not end a run that may still answer.
const _: () = assert!(RUN_LIMIT.as_secs() < ANSWER_MINUTES.unsigned_abs() as u64 * 60);

const NOT_QUEUED: &str = "Your request could not be queued. Please ask again.";
const SWITCHED_OFF: &str = "The assistant was turned off before it got to your request. \
                            Nothing was changed.";
const NOT_WORKING: &str = "Something went wrong on the site before there was an answer. \
    Nothing was changed. Please ask again.";
const MODEL_FAILED: &str = "The AI model did not answer. \
    Nothing was changed. Please try again in a few minutes.";
const TOO_LONG: &str = "The assistant took too long. \
    Nothing was changed. Please ask again, perhaps for less at once.";
const NO_ANSWER: &str = "The assistant stopped without an answer. \
    Nothing was changed. Please ask again, perhaps for less at once.";

/// Whether `principal` could carry out any step at all.
pub fn may_ask(principal: &Principal) -> bool {
    policy::PLANNERS
        .iter()
        .any(|cap| principal.ensure(*cap).is_ok())
}

/// Refuses an API key, whose rights the run would not know, and someone who
/// could change nothing.
///
/// # Errors
/// `Forbidden` for both.
pub fn ensure_may_ask(principal: &Principal) -> ApiResult<()> {
    if !matches!(principal, Principal::Session(_)) {
        return Err(AppError::forbidden("an API key cannot use this assistant").into());
    }
    if !may_ask(principal) {
        return Err(AppError::forbidden("you may not change posts, terms or comments").into());
    }
    Ok(())
}

/// Stores the request of a signed-in person and queues its run. What can be
/// refused without a model is refused here.
///
/// # Errors
/// `Forbidden` for an API key, whose rights the run would not know, and for
/// someone who could change nothing. `Validation` for an empty or too long
/// request, and for a site with no usable model.
pub async fn ask(state: &AppState, principal: &Principal, request: &str) -> ApiResult<i64> {
    ensure_may_ask(principal)?;
    let user = principal.user();
    let request = request.trim();
    asked(user, request, chrono_tz::UTC).validate()?;
    ai_registry::chain(state, ModelKind::Text).await?;

    let repo = AdminPlansRepo::new(state.pool.clone());
    let id = repo.ask(user.id, request).await?;
    let payload = json!({ "request_id": id });
    if let Err(err) = vyasa_jobs::queue::enqueue(&state.pool, JOB_KIND, payload, None).await {
        repo.end(id, AdminPlanEnd::Failed(NOT_QUEUED)).await?;
        return Err(err.into());
    }
    state.publisher_notify.notify_one();
    Ok(id)
}

/// The request as the assistant gets it.
fn asked(user: &UserRow, request: &str, zone: chrono_tz::Tz) -> AdminRequest {
    let name = user.display_name.trim();
    AdminRequest {
        request: request.to_owned(),
        user_name: if name.is_empty() {
            user.username.clone()
        } else {
            name.to_owned()
        },
        role: crate::rest::roles::role_name(user),
        now: format!(
            "{} ({zone})",
            chrono::Utc::now()
                .with_timezone(&zone)
                .format("%A, %Y-%m-%d %H:%M")
        ),
    }
}

/// The job body. A run costs money, so it is made once: its failure is
/// recorded on the request, and a second delivery does not call the model.
///
/// # Errors
/// Only when the request itself cannot be read or written.
pub async fn run(state: &AppState, id: i64) -> Result<(), AppError> {
    let repo = AdminPlansRepo::new(state.pool.clone());
    // Delivered again while it runs, or after it ended: left alone. A run that
    // was cut off is ended by the sweep.
    let Some(row) = repo.start(id).await? else {
        return Ok(());
    };
    // Asked while the assistant was on: a run now would still cost money.
    if !state.config.cms_assistant {
        repo.end(id, AdminPlanEnd::Failed(SWITCHED_OFF)).await?;
        return Ok(());
    }
    match tokio::time::timeout(RUN_LIMIT, run_started(state, &repo, &row)).await {
        Ok(Ok(())) => {}
        Ok(Err(ApiError(err))) => {
            // The code only: a provider's message can repeat what it was sent.
            tracing::warn!(plan_id = id, code = %err.error_code(), "administration request failed");
            repo.end(id, AdminPlanEnd::Failed(&told(&err))).await?;
        }
        Err(_) => {
            tracing::warn!(plan_id = id, "administration request took too long");
            repo.end(id, AdminPlanEnd::Failed(TOO_LONG)).await?;
        }
    }
    Ok(())
}

/// What the person reads about a failed run. Two kinds of message stay out of
/// it: the site's own faults, which can name a table or a file, and those of a
/// run in progress, which quote the provider's reply as it came.
fn told(err: &AppError) -> String {
    match err {
        AppError::Db { .. } | AppError::Internal { .. } => NOT_WORKING.to_owned(),
        AppError::External { provider, .. } if *provider == ERROR_SOURCE => MODEL_FAILED.to_owned(),
        err => err.client_message(),
    }
}

async fn run_started(state: &AppState, repo: &AdminPlansRepo, row: &AdminPlanRow) -> ApiResult<()> {
    // Read again: rights can be withdrawn while a request waits.
    let user = state.users.get(row.owner_id).await?;
    if user.suspended_at.is_some() {
        return Err(AppError::forbidden("this account is suspended").into());
    }
    let zone = super::zone(state).await?;
    let request = asked(&user, &row.request, zone);
    let principal = Principal::Session(CurrentUser {
        token: String::new(),
        user,
    });
    if !may_ask(&principal) {
        return Err(AppError::forbidden("you may not change posts, terms or comments").into());
    }

    // The month's cap is checked here, once: a run that starts below it may
    // end above it, by its own few replies at most.
    let provider = ai_registry::chain(state, ModelKind::Text).await?;
    let sink = ai_registry::sink(state).await;
    let (harness, sarathi) = crate::theme_assistant::pick_harness(state, ModelKind::Text).await;
    let model = provider.primary_model().to_owned();
    let host = Host::new(state, &principal, zone);
    let outcome = vyasa_ai::admin::run(
        harness,
        &provider,
        sarathi.as_ref(),
        &sink,
        &model,
        &request,
        &host,
    )
    .await?;

    let id = row.id;
    match outcome {
        // Checked once more, by the code that stores the preview: the site
        // can have changed since the assistant's own check.
        AdminOutcome::Plan(steps) => match prepare(state, &principal, id, &steps).await? {
            Prepared::Ready(_) => {}
            Prepared::Nothing => {
                repo.end(id, AdminPlanEnd::Nothing(to_json(&steps)?))
                    .await?;
            }
            Prepared::Refused(refusal) => {
                repo.end(id, AdminPlanEnd::Refused(&refusal.to_string()))
                    .await?;
            }
        },
        AdminOutcome::Nothing(steps) => {
            repo.end(id, AdminPlanEnd::Nothing(to_json(&steps)?))
                .await?;
        }
        AdminOutcome::Question { question, readings } => {
            let question = to_json(&Question { question, readings })?;
            repo.end(id, AdminPlanEnd::Question(question)).await?;
        }
        AdminOutcome::Refused { reason } => {
            repo.end(id, AdminPlanEnd::Refused(&reason)).await?;
        }
        AdminOutcome::Stopped => {
            repo.end(id, AdminPlanEnd::Failed(NO_ANSWER)).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_run_shows_no_raw_message() {
        let raw = "HTTP 400: {\"input\": \"Pin the zebra post\"}";
        for (err, expected) in [
            (AppError::external(ERROR_SOURCE, raw), MODEL_FAILED),
            (AppError::internal_msg(raw), NOT_WORKING),
            (AppError::db(raw), NOT_WORKING),
        ] {
            assert_eq!(told(&err), expected);
        }
        // A sentence written for people is kept.
        let limited = AppError::external("ai", "Wait a minute and try again.");
        assert!(told(&limited).contains("Wait a minute"));
    }
}
