//! The job of a site audit: reads what a signed-out reader can open, runs
//! the rules and stores their findings. It writes nothing else.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;
use vyasa_ai::audit::rules::{self, Detail, Finding, Page, Shapes, Site};
use vyasa_common::AppError;
use vyasa_core::BlockDocument;
use vyasa_db::content_models::PostType;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{NewSiteAuditFinding, PostsRepo, SiteAuditsRepo};
use vyasa_themes::TokenSet;

use crate::policy::PublicTypes;
use crate::state::AppState;

/// The job kind.
pub const JOB_KIND: &str = "site_audit";

/// How long the reading may take. The job's lease is ten minutes, and the
/// rules and the store still have to run after it.
const READ_FOR: Duration = Duration::from_mins(7);

/// What a partial audit says.
const PARTIAL: &str = "The site was too large to read in one run. Broken links and pages \
                       nothing links to were not checked, and pages not read are missing.";

/// Runs one audit. A failure is stored on it, so the queue never repeats it.
///
/// # Errors
/// Only when the failure itself cannot be stored.
pub async fn run(state: &AppState, id: i64) -> Result<(), AppError> {
    let repo = SiteAuditsRepo::new(state.pool.clone());
    if !repo.take_up(id).await? {
        // Given a second time: the worker that took it up is gone.
        return repo.fail_cut_off(id).await;
    }
    if !state.config.cms_assistant {
        return repo.fail(id, "the site assistant was switched off").await;
    }
    if let Err(err) = audit(state, &repo, id).await {
        tracing::warn!(audit = id, "site audit failed: {err}");
        repo.fail(id, "the audit could not finish").await?;
    }
    Ok(())
}

/// What was read.
struct Read {
    site: Site,
    /// Fingerprint of each page as read.
    hashes: HashMap<i64, String>,
    skipped: i32,
    partial: bool,
}

async fn audit(state: &AppState, repo: &SiteAuditsRepo, id: i64) -> Result<(), AppError> {
    let Some(read) = read_site(state, repo, id).await? else {
        return Ok(()); // cancelled
    };
    let Read {
        site,
        hashes,
        skipped,
        partial,
    } = read;
    let pages = i32::try_from(site.pages.len()).unwrap_or(i32::MAX);
    let mut findings = tokio::task::spawn_blocking(move || rules::audit(&site))
        .await
        .map_err(|err| AppError::internal_msg(format!("audit task: {err}")))?;
    if partial {
        // An unread page may be a link's target or hold the only link to one.
        findings.retain(|f| !matches!(f.detail, Detail::BrokenLink { .. } | Detail::Orphan {}));
    }
    let findings = findings
        .into_iter()
        .map(|f| stored(f, &hashes))
        .collect::<Result<Vec<_>, _>>()?;
    repo.finish(id, pages, skipped, partial.then_some(PARTIAL), &findings)
        .await
}

fn stored(
    finding: Finding,
    hashes: &HashMap<i64, String>,
) -> Result<NewSiteAuditFinding, AppError> {
    let json = |err: serde_json::Error| AppError::internal_msg(format!("finding: {err}"));
    Ok(NewSiteAuditFinding {
        kind: finding.detail.kind(),
        post_id: finding.page,
        other_post_id: finding.other,
        read_hash: finding.page.and_then(|page| hashes.get(&page).cloned()),
        block: serde_json::to_value(finding.block).map_err(json)?,
        detail: serde_json::to_value(finding.detail).map_err(json)?,
    })
}

/// `None` when the audit was cancelled while reading.
async fn read_site(
    state: &AppState,
    repo: &SiteAuditsRepo,
    id: i64,
) -> Result<Option<Read>, AppError> {
    const BATCH: i64 = 100;
    let started = Instant::now();
    let types = PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let pattern = crate::permalinks::pattern(state).await;
    let mut pages = Vec::new();
    let mut also_open = Vec::new();
    let mut hashes = HashMap::new();
    let mut seen = 0;
    let mut partial = false;
    let posts = PostsRepo::new(state.pool.clone());
    let mut after = 0;
    loop {
        if repo.get(id).await?.status != "running" {
            return Ok(None);
        }
        if started.elapsed() > READ_FOR {
            partial = true;
            break;
        }
        let rows = posts.published_after(after, BATCH).await?;
        let last = i64::try_from(rows.len()).is_ok_and(|len| len < BATCH);
        after = rows.last().map_or(after, |post| post.id);
        for post in rows {
            if !types.opens(post.post_type) {
                continue;
            }
            let mut addresses = vec![pattern.path_for(&post)];
            if post.post_type == PostType::Post {
                addresses.push(format!("/post/{}", post.slug));
            }
            seen += 1;
            if post.password_hash.is_some() {
                also_open.extend(addresses);
                continue;
            }
            let hash = post_base(&post);
            // One unreadable document must not fail the whole audit.
            let Ok(document) = BlockDocument::from_json(post.content) else {
                tracing::warn!(post = post.id, "site audit skipped an unreadable document");
                also_open.extend(addresses);
                continue;
            };
            hashes.insert(post.id, hash);
            pages.push(Page {
                id: post.id,
                addresses,
                document,
            });
        }
        if last {
            break;
        }
    }
    // Entries behind a password or with an unreadable document.
    let skipped = i32::try_from(seen - pages.len()).unwrap_or(i32::MAX);

    let mut menu = Vec::new();
    for found in state.menus.list().await? {
        let items = state.menus.items(found.id).await?;
        menu.extend(items.into_iter().map(|item| item.url));
    }
    let tokens = match state.themes.get_active().await? {
        Some(active) => serde_json::from_value::<TokenSet>(active.tokens)
            .map_err(|err| AppError::internal_msg(format!("theme tokens: {err}")))?,
        None => TokenSet::default(),
    };
    let site = Site {
        now: chrono::Utc::now(),
        hosts: hosts(state).await,
        pages,
        also_open,
        menu,
        redirects: repo.redirects().await?,
        shapes: Shapes {
            posts: pattern,
            types: PostType::custom_types()
                .into_iter()
                .map(|name| PostType::Custom(name).base().to_owned())
                .collect(),
        },
        colours: rules::theme_pairs(&tokens),
    };
    Ok(Some(Read {
        site,
        hashes,
        skipped,
        partial,
    }))
}

/// The host of `site_url`, with its port where it names one.
async fn hosts(state: &AppState) -> Vec<String> {
    let url = state.options.get("site_url").await.ok();
    url.as_ref()
        .and_then(Value::as_str)
        .and_then(|raw| url::Url::parse(raw.trim()).ok())
        .and_then(|url| {
            let host = url.host_str()?;
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        })
        .into_iter()
        .collect()
}
