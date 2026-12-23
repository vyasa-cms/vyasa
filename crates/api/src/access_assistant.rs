//! The accessibility assistant as a job: one request on a post becomes one
//! run over all its faults and, when something could be repaired, one
//! proposal a person reviews. Nothing here writes to the post, and no model
//! is called for a fault that code settles.

use std::collections::HashMap;

use serde_json::{json, Value};
use vyasa_ai::access::{AccessOutcome, AccessRequest, Facts, Left, Target as LinkTarget, Why};
use vyasa_common::AppError;
use vyasa_core::accessibility::{self, Answer, Fault, Rule, Settled};
use vyasa_core::ai_models::ModelKind;
use vyasa_core::block::BlockDocument;
use vyasa_core::proposal::{ProposalService, Propose, Target, TaskKind};
use vyasa_db::content_models::{MediaRow, PostRow};
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{AssistantRequestRow, AssistantRequestsRepo, MediaRepo, NewAssistantRequest};

use crate::ai_registry;
use crate::policy::PublicTypes;
use crate::public::page_meta::excerpt_for;
use crate::seo_assistant::{open_to_readers, other_posts};
use crate::state::AppState;

/// The job kind.
pub const JOB_KIND: &str = "ai_access";
/// What a person reads when the post changed under a queued request.
const MOVED: &str = "the post changed after you asked; ask again";

/// How a run ended.
struct Done {
    proposal_id: Option<i64>,
    note: Option<String>,
}

fn attr<'a>(content: &'a BlockDocument, fault: &Fault, key: &str) -> Option<&'a Value> {
    accessibility::faulty_block(content, fault)?.attrs.get(key)
}

fn media_id(content: &BlockDocument, fault: &Fault) -> Option<i64> {
    attr(content, fault, "mediaId").and_then(Value::as_i64)
}

/// The part of `address` that names a page of this site, or `None` when it
/// goes elsewhere.
fn own_path<'a>(address: &'a str, site_url: &str) -> Option<&'a str> {
    let site = site_url.trim_end_matches('/');
    let path = match address.strip_prefix(site) {
        Some(rest) if !site.is_empty() => rest,
        _ => address,
    };
    // `//host/…` goes to another host.
    if !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or(path);
    Some(path.trim_end_matches('/'))
}

/// The last part of an image's address, for one the library does not have.
fn file_name_of(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').next().unwrap_or("")
}

/// What is known about the images without a text.
async fn image_facts(
    state: &AppState,
    content: &BlockDocument,
    faults: &[Fault],
    request: &mut AccessRequest,
) -> Result<(), AppError> {
    let images = || faults.iter().filter(|f| f.rule == Rule::MissingAlt);
    let mut ids: Vec<i64> = images().filter_map(|f| media_id(content, f)).collect();
    ids.sort_unstable();
    ids.dedup();
    let rows = MediaRepo::new(state.pool.clone())
        .get_many_live(&ids)
        .await?;
    let library: HashMap<i64, MediaRow> = rows.into_iter().map(|row| (row.id, row)).collect();
    for fault in images() {
        let row = media_id(content, fault).and_then(|id| library.get(&id));
        let url = attr(content, fault, "url").and_then(Value::as_str);
        let facts = Facts {
            library_caption: row
                .and_then(|row| row.caption.as_deref())
                .map(accessibility::plain_text)
                .unwrap_or_default(),
            file_name: row.map_or_else(
                || file_name_of(url.unwrap_or("")).to_owned(),
                |row| row.file_name.clone(),
            ),
            target: None,
        };
        request.facts.insert(fault.clone(), facts);
    }
    request.library_alts = library
        .into_values()
        .filter_map(|row| Some((u64::try_from(row.id).ok()?, row.alt?)))
        .collect();
    Ok(())
}

/// The title and excerpt of the pages the vague links go to. Only of a page a
/// reader can open: nothing of a draft or a protected page reaches the model
/// or the proposal, whoever asked.
async fn link_facts(
    state: &AppState,
    post: &PostRow,
    content: &BlockDocument,
    faults: &[Fault],
    request: &mut AccessRequest,
) -> Result<(), AppError> {
    let links: Vec<(&Fault, String)> = faults
        .iter()
        .filter_map(|f| Some((f, accessibility::faulty_link(content, f)?.target)))
        .collect();
    if links.is_empty() {
        return Ok(());
    }
    let site_url = state.options_service.site_url().await?;
    let permalinks = crate::permalinks::pattern(state).await;
    let types = PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let rows = other_posts(state, post.id).await?;
    let open: HashMap<String, &PostRow> = rows
        .iter()
        .filter(|p| open_to_readers(p, &types))
        .map(|p| {
            let path = permalinks.path_for(p);
            (path.trim_end_matches('/').to_owned(), p)
        })
        .collect();
    for (fault, address) in links {
        if let Some(target) = own_path(&address, &site_url).and_then(|path| open.get(path)) {
            let facts = Facts {
                target: Some(LinkTarget {
                    title: target.title.clone(),
                    excerpt: excerpt_for(target),
                }),
                ..Facts::default()
            };
            request.facts.insert(fault.clone(), facts);
        }
    }
    Ok(())
}

/// The run's view of the post and the site.
async fn request_for(state: &AppState, post: &PostRow) -> Result<AccessRequest, AppError> {
    let content = BlockDocument::from_json(post.content.clone())?;
    let faults = accessibility::faults(&content);
    let mut request = AccessRequest {
        site_name: state.options_service.site_identity().await?.title,
        title: post.title.clone(),
        excerpt: excerpt_for(post),
        content: content.clone(),
        library_alts: HashMap::new(),
        facts: HashMap::new(),
    };
    image_facts(state, &content, &faults, &mut request).await?;
    link_facts(state, post, &content, &faults, &mut request).await?;
    Ok(request)
}

/// Stores a request and queues its run. Everything that can be refused
/// without a model is refused here, so the person hears it at once.
///
/// # Errors
/// [`AppError::Conflict`] when the post is not the one the person read or a
/// request about it is still running, and [`AppError::Validation`] for a page
/// without faults, or for a site with no usable model when one is needed.
pub async fn ask(
    state: &AppState,
    post: &PostRow,
    read_hash: &str,
    asked_by: i64,
) -> Result<i64, AppError> {
    if post_base(post) != read_hash {
        return Err(AppError::conflict(
            "the post changed since you opened it; reload and ask again",
        ));
    }
    let still_running =
        || AppError::conflict("a request about this post is still running; wait for it");
    let repo = AssistantRequestsRepo::new(state.pool.clone());
    repo.end_abandoned(post.id).await?;
    // Before the page's facts are gathered, which reads other posts.
    if repo.in_flight(post.id, TaskKind::Access.as_str()).await? {
        return Err(still_running());
    }
    let request = request_for(state, post).await?;
    match vyasa_ai::access::without_model(&request) {
        Some(ran) if ran.outcome == AccessOutcome::Clean => {
            return Err(AppError::validation(
                "the accessibility check finds nothing to fix in this post",
            ));
        }
        Some(_) => {}
        None => {
            ai_registry::chain(state, ModelKind::Text).await?;
        }
    }

    let row = repo
        .create(&NewAssistantRequest {
            post_id: post.id,
            task_kind: TaskKind::Access.as_str(),
            input: &json!({}),
            read_hash,
            created_by: Some(asked_by),
        })
        .await?
        .ok_or_else(still_running)?;
    let payload = json!({ "request_id": row.id });
    if let Err(err) = vyasa_jobs::queue::enqueue(&state.pool, JOB_KIND, payload, None).await {
        // Nothing would ever run it, and it would hold the post's one place.
        repo.finish(row.id, true, None, Some("could not be queued; ask again"))
            .await?;
        return Err(err);
    }
    state.publisher_notify.notify_one();
    Ok(row.id)
}

/// The job body. A run costs money, so it is made once: its failure is
/// recorded on the request, and a second delivery does not call the model.
///
/// # Errors
/// Only when the request itself cannot be read or written.
pub async fn run(state: &AppState, request_id: i64) -> Result<(), AppError> {
    let repo = AssistantRequestsRepo::new(state.pool.clone());
    let Some(row) = repo.start(request_id).await? else {
        return Ok(());
    };
    match run_started(state, &repo, &row).await {
        Ok(done) => {
            repo.finish(row.id, false, done.proposal_id, done.note.as_deref())
                .await
        }
        Err(err) => {
            tracing::warn!(request_id, error = %err, "accessibility assistant run failed");
            repo.finish(row.id, true, None, Some(&err.client_message()))
                .await
        }
    }
}

/// Where a fault is, for the panel: `subject` is the heading's text, the
/// link's address or the image's address.
fn place_of(content: &BlockDocument, fault: &Fault) -> Value {
    let read = |key| {
        attr(content, fault, key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let subject = match fault.rule {
        Rule::SkippedHeading => accessibility::plain_text(read("text")),
        Rule::VagueLink => accessibility::faulty_link(content, fault)
            .map(|link| link.target)
            .unwrap_or_default(),
        Rule::MissingAlt => read("url").to_owned(),
        Rule::TableWithoutHeader => String::new(),
    };
    json!({
        "rule": fault.rule.as_str(),
        "path": fault.path,
        "link": fault.link,
        "subject": subject,
        "media_id": media_id(content, fault).map(|id| id.to_string()),
    })
}

/// The faults of a post as it is stored, for a person who opens the panel.
///
/// # Errors
/// [`AppError::Validation`] when the stored content cannot be read.
pub fn faults_of(post: &PostRow) -> Result<Vec<Value>, AppError> {
    let content = BlockDocument::from_json(post.content.clone())?;
    let faults = accessibility::faults(&content);
    Ok(faults.iter().map(|f| place_of(&content, f)).collect())
}

/// One repair with what stood there before and what stands there now.
fn repair_of(content: &BlockDocument, one: &Settled) -> Value {
    let words = accessibility::faulty_link(content, &one.fault).map(|link| link.words);
    let first_row = || {
        let block = accessibility::faulty_block(content, &one.fault);
        block.and_then(|b| accessibility::table_rows(b, 1).pop())
    };
    let level = attr(content, &one.fault, "level");
    let (how, before, after) = match &one.answer {
        Answer::Level(level_now) => ("level", json!(level), json!(level_now)),
        Answer::LinkWords(now) => ("words", json!(words), json!(now)),
        Answer::MoveLink(now) => ("moved", json!(words), json!(now)),
        Answer::FirstRow => ("first_row", Value::Null, json!(first_row())),
        Answer::Header(now) => ("header", Value::Null, json!(now)),
        Answer::Alt(now) => ("alt", Value::Null, json!(now)),
        Answer::Decorative => ("decorative", Value::Null, Value::Null),
        Answer::Layout => ("layout", Value::Null, Value::Null),
        Answer::NoFacts => ("no_facts", Value::Null, Value::Null),
    };
    let mut out = place_of(content, &one.fault);
    out["how"] = json!(how);
    out["before"] = before;
    out["after"] = after;
    out
}

fn left_of(content: &BlockDocument, one: &Left) -> Value {
    let (why, reason) = match &one.why {
        Why::NoFacts => ("no_facts", None),
        Why::NotSettled(reason) => ("not_settled", reason.as_deref()),
        Why::NextRun => ("next_run", None),
    };
    let mut out = place_of(content, &one.fault);
    out["why"] = json!(why);
    out["reason"] = json!(reason);
    out
}

/// What the panel shows: each repair, old beside new, and what is left.
fn result_of(content: &BlockDocument, repairs: &[Settled], left: &[Left]) -> Value {
    let repairs: Vec<Value> = repairs.iter().map(|one| repair_of(content, one)).collect();
    let left: Vec<Value> = left.iter().map(|one| left_of(content, one)).collect();
    json!({ "repairs": repairs, "left": left })
}

/// One line for the list of proposals.
fn summary_of(repairs: &[Settled]) -> String {
    let parts: Vec<String> = [
        (Rule::SkippedHeading, "heading level", "heading levels"),
        (Rule::VagueLink, "link", "links"),
        (Rule::TableWithoutHeader, "table", "tables"),
        (Rule::MissingAlt, "image", "images"),
    ]
    .into_iter()
    .filter_map(|(rule, one, many)| {
        let count = repairs.iter().filter(|r| r.fault.rule == rule).count();
        let name = if count == 1 { one } else { many };
        (count > 0).then(|| format!("{count} {name}"))
    })
    .collect();
    format!("Accessibility: {}", parts.join(", "))
}

async fn run_started(
    state: &AppState,
    repo: &AssistantRequestsRepo,
    row: &AssistantRequestRow,
) -> Result<Done, AppError> {
    let post = state.posts.get(row.post_id).await?;
    crate::writing_assistant::still_may_edit(state, &post, row.created_by).await?;
    if post_base(&post) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }
    let request = request_for(state, &post).await?;

    let ran = if let Some(ran) = vyasa_ai::access::without_model(&request) {
        ran
    } else {
        let provider = ai_registry::chain(state, ModelKind::Text).await?;
        let sink = ai_registry::sink(state).await;
        let (harness, sarathi) = crate::theme_assistant::pick_harness(state, ModelKind::Text).await;
        let model = provider.primary_model().to_owned();
        vyasa_ai::access::run(
            harness,
            &provider,
            sarathi.as_ref(),
            &sink,
            &model,
            &request,
        )
        .await?
    };
    // The model takes minutes. What it repaired must still be the page, or
    // the proposal could never be accepted.
    if post_base(&state.posts.get(row.post_id).await?) != row.read_hash {
        return Err(AppError::conflict(MOVED));
    }

    let (content, repairs) = match ran.outcome {
        AccessOutcome::Changed { content, repairs } => (content, repairs),
        AccessOutcome::Clean | AccessOutcome::Nothing => {
            repo.set_result(row.id, &result_of(&request.content, &[], &ran.left))
                .await?;
            return Ok(Done {
                proposal_id: None,
                note: Some("nothing could be fixed; see what is left".into()),
            });
        }
    };
    // First, so that no proposal is ever shown without its repairs.
    repo.set_result(row.id, &result_of(&request.content, &repairs, &ran.left))
        .await?;
    let content = serde_json::to_value(&content)
        .map_err(|e| AppError::internal_msg(format!("repaired post not stored: {e}")))?;
    let proposal = ProposalService::new(
        state.pool.clone(),
        state.posts.clone(),
        state.terms.clone(),
        state.options_service.clone(),
    )
    .propose(
        Propose {
            target: Target::Post(post.id),
            task: TaskKind::Access,
            summary: summary_of(&repairs),
            change: json!({ "content": content }),
            base: Some(row.read_hash.clone()),
        },
        row.created_by,
    )
    .await?;
    Ok(Done {
        proposal_id: Some(proposal.id),
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_address_of_this_site_has_a_path() {
        let site = "https://x.test/";
        for (address, wanted) in [
            ("/restore/", Some("/restore")),
            ("https://x.test/restore?a=1#top", Some("/restore")),
            ("https://x.test", None),
            ("https://x.test.evil.example/restore", None),
            ("//other.example/restore", None),
            ("https://other.example/restore", None),
            ("#top", None),
            ("mailto:a@x.test", None),
        ] {
            assert_eq!(own_path(address, site), wanted, "{address}");
        }
        assert_eq!(own_path("/restore", ""), Some("/restore"));
    }

    #[test]
    fn a_file_name_is_the_last_part_of_the_address() {
        assert_eq!(file_name_of("https://x.test/a/rack.png?w=2"), "rack.png");
        assert_eq!(file_name_of(""), "");
    }

    #[test]
    fn the_summary_counts_each_rule() {
        let one = |rule| Settled {
            fault: Fault {
                rule,
                path: vec![0],
                link: None,
            },
            answer: Answer::Decorative,
        };
        let repairs = [
            one(Rule::MissingAlt),
            one(Rule::VagueLink),
            one(Rule::MissingAlt),
        ];
        assert_eq!(summary_of(&repairs), "Accessibility: 1 link, 2 images");
    }
}
