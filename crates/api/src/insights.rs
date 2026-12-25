//! The weekly note on the site's own traffic: what a run reads, the run
//! itself and the hourly look that asks for one. A run writes its note and
//! nothing else.

use std::collections::{BTreeMap, HashMap};

use chrono::{Days, NaiveDate};
use serde_json::json;
use vyasa_ai::insights::{NoteRequest, MAX_TOKENS};
use vyasa_common::AppError;
use vyasa_core::ai_models::ModelKind;
use vyasa_core::insights::{judge, long_enough, History, Report, Series, DAYS};
use vyasa_db::repo::insight_notes::{InsightNoteRow, InsightNotesRepo};

use crate::ai_registry;
use crate::state::AppState;

/// The job that writes a note.
pub const JOB_KIND: &str = "site_insights";

/// Fewest views in the last week for a referring host to be read at all.
const REFERRER_FLOOR: i64 = 20;
/// Days between one note and the next.
const WEEK: u64 = 7;

/// Where the notes are kept.
pub fn notes(state: &AppState) -> InsightNotesRepo {
    InsightNotesRepo::new(state.pool.clone())
}

/// Whether the site has turned the note on.
///
/// # Errors
/// Propagates repository errors.
pub async fn switched_on(state: &AppState) -> Result<bool, AppError> {
    Ok(state.config.cms_assistant && state.options_service.analytics_insights().await?)
}

/// Starts the note of the week that ended yesterday and queues its run.
/// `None` while a run is running.
///
/// # Errors
/// A validation error while the history is too short; database errors.
pub async fn start(state: &AppState) -> Result<Option<InsightNoteRow>, AppError> {
    let window = state.audience.view_window().await?;
    if !long_enough(window.today, window.oldest) {
        return Err(AppError::validation(
            "there is not enough view history for a note yet",
        ));
    }
    let week_end = window.today - Days::new(1);
    let Some(note) = notes(state).start(week_end).await? else {
        return Ok(None);
    };
    let payload = json!({ "note_id": note.id });
    if let Err(error) = vyasa_jobs::queue::enqueue(&state.pool, JOB_KIND, payload, None).await {
        // The enqueue error is the one to report; a note left running is
        // ended later as abandoned.
        if let Err(also) = notes(state)
            .fail(note.id, "the run could not be queued")
            .await
        {
            tracing::warn!(error = %also, "insight note left running");
        }
        return Err(error);
    }
    state.publisher_notify.notify_one();
    Ok(Some(note))
}

/// Writes the note a job was queued for. A failure is recorded on the note
/// and is not retried.
///
/// # Errors
/// Database errors while reading or recording the note.
pub async fn run(state: &AppState, note_id: i64) -> Result<(), AppError> {
    let repo = notes(state);
    let Some(note) = repo.get(note_id).await? else {
        return Ok(());
    };
    if note.status != "running" {
        return Ok(());
    }
    if let Err(error) = write(state, &note).await {
        tracing::warn!(note_id, "traffic note failed: {error}");
        repo.fail(note_id, "the note could not be made").await?;
    }
    Ok(())
}

async fn write(state: &AppState, note: &InsightNoteRow) -> Result<(), AppError> {
    if !switched_on(state).await? {
        return Err(AppError::validation("the note was turned off"));
    }
    let (history, ids) = history(state, note.week_end + Days::new(1)).await?;
    let report =
        judge(&history).ok_or_else(|| AppError::validation("the view history is too short"))?;
    let findings =
        serde_json::to_value(&report).map_err(|e| AppError::internal(e, "insight report"))?;
    // With nothing found there is nothing to put into words, or to pay for.
    let (text, not_done) = if report.findings.is_empty() {
        (None, None)
    } else {
        // The site's own reads fail the note; only the model's side leaves it
        // without text.
        let request = request_of(state, report, &ids).await?;
        match words(state, &request).await {
            Ok(Some(text)) => (Some(text), None),
            Ok(None) => (
                None,
                Some("no text was written: the model gave no note that could be kept"),
            ),
            Err(error) => {
                tracing::warn!(note_id = note.id, "no words for the traffic note: {error}");
                (
                    None,
                    Some("no text was written: the AI model or the month's AI budget is not available"),
                )
            }
        }
    };
    if !notes(state)
        .finish(note.id, &findings, text.as_deref(), not_done)
        .await?
    {
        tracing::warn!(
            note_id = note.id,
            "the traffic note had already ended; findings dropped"
        );
    }
    Ok(())
}

/// What the model is told.
async fn request_of(
    state: &AppState,
    report: Report,
    ids: &BTreeMap<String, i64>,
) -> Result<NoteRequest, AppError> {
    let named: Vec<(&str, i64)> = report
        .findings
        .iter()
        .filter_map(|f| ids.get(&f.subject).map(|id| (f.subject.as_str(), *id)))
        .collect();
    let by_id: HashMap<i64, String> = notes(state)
        .titles(&named.iter().map(|(_, id)| *id).collect::<Vec<_>>())
        .await?
        .into_iter()
        .collect();
    let titles = named
        .iter()
        .filter_map(|(path, id)| Some(((*path).to_owned(), by_id.get(id)?.clone())))
        .collect();
    Ok(NoteRequest {
        site_name: state.options_service.site_identity().await?.title,
        report,
        titles,
    })
}

/// Asks the model to put the findings into words.
async fn words(state: &AppState, request: &NoteRequest) -> Result<Option<String>, AppError> {
    let provider = ai_registry::capped_chain(state, ModelKind::Text, Some(MAX_TOKENS)).await?;
    let sink = ai_registry::sink(state).await;
    let (harness, mut sarathi) = crate::theme_assistant::pick_harness(state, ModelKind::Text).await;
    if let Some(sarathi) = &mut sarathi {
        sarathi.max_tokens = sarathi.max_tokens.min(MAX_TOKENS);
    }
    let model = provider.primary_model().to_owned();
    vyasa_ai::insights::run(harness, &provider, sarathi.as_ref(), &sink, &model, request).await
}

/// What the rules read, and the id of the entry at each path.
async fn history(
    state: &AppState,
    today: NaiveDate,
) -> Result<(History, BTreeMap<String, i64>), AppError> {
    let oldest = state.audience.view_window().await?.oldest;
    let days = i32::try_from(DAYS).unwrap_or(i32::MAX);
    let paths = state.audience.daily_path_views(today, days).await?;
    let referrers = state
        .audience
        .daily_referrer_views(today, days, REFERRER_FLOOR)
        .await?;
    let pattern = crate::permalinks::pattern(state).await;
    let ids: BTreeMap<String, i64> = vyasa_db::repo::PostsRepo::new(state.pool.clone())
        .open_posts_and_pages()
        .await?
        .iter()
        .map(|row| (pattern.path_for_candidate(row), row.id))
        .collect();
    let history = History {
        today,
        oldest,
        entries: ids.keys().cloned().collect(),
        redirects: notes(state).redirects().await?,
        paths: series(today, paths),
        referrers: series(today, referrers),
    };
    Ok((history, ids))
}

/// One number a day for each name, a day without a view being 0.
fn series(today: NaiveDate, rows: Vec<(NaiveDate, String, i64)>) -> Vec<Series> {
    let first = today - Days::new(DAYS as u64);
    let mut by_name: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for (day, name, views) in rows {
        let Ok(index) = usize::try_from(day.signed_duration_since(first).num_days()) else {
            continue;
        };
        let counts = by_name.entry(name).or_insert_with(|| vec![0; DAYS]);
        if let Some(count) = counts.get_mut(index) {
            *count = u64::try_from(views).unwrap_or(0);
        }
    }
    by_name
        .into_iter()
        .map(|(name, views)| Series { name, views })
        .collect()
}

/// Ends the runs that were cut off, and asks for a note when the site wants
/// one and none ends within the last week.
async fn look(state: &AppState) -> Result<(), AppError> {
    let repo = notes(state);
    repo.end_abandoned().await?;
    if !switched_on(state).await? {
        return Ok(());
    }
    let window = state.audience.view_window().await?;
    let recent = window.today - Days::new(WEEK);
    if !long_enough(window.today, window.oldest)
        || repo
            .newest_week_end()
            .await?
            .is_some_and(|end| end >= recent)
    {
        return Ok(());
    }
    start(state).await?;
    Ok(())
}

/// Ends the notes a restart cut off. Call before the job workers start.
pub async fn end_interrupted(state: &AppState) {
    if let Err(error) = notes(state).end_interrupted().await {
        tracing::warn!("ending the interrupted traffic notes failed: {error}");
    }
}

/// Looks at the start and then every hour.
pub fn spawn_look(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_hours(1));
        loop {
            every.tick().await;
            if let Err(error) = look(&state).await {
                tracing::warn!("the look for a traffic note failed: {error}");
            }
        }
    })
}
