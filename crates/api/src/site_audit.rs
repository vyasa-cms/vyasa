//! The job of a site audit: reads what a signed-out reader can open, runs
//! the rules and stores their findings. It writes nothing else.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard};
use vyasa_ai::audit::rules::{self, Detail, Finding, Page, Shapes, Site};
use vyasa_common::AppError;
use vyasa_core::BlockDocument;
use vyasa_db::content_models::PostType;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::themes::ThemeRow;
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

/// Held while an audit reads and evaluates. Cancelling frees the running
/// slot at once, but rule evaluation cannot be stopped: the next audit waits
/// for it here instead of running beside it. It is taken before the run is
/// stamped as started, so the wait does not make the run look cut off.
static EVALUATING: Mutex<()> = Mutex::const_new(());

/// Runs one audit. A failure is stored on it, so the queue never repeats it.
///
/// # Errors
/// Only when the failure itself cannot be stored.
pub async fn run(state: &AppState, id: i64) -> Result<(), AppError> {
    let repo = SiteAuditsRepo::new(state.pool.clone());
    // Given a second time: return without waiting. The first worker may only
    // have outlived its lease; if it is gone, the next start fails the stale run.
    if !repo.is_waiting(id).await? {
        return Ok(());
    }
    let evaluating = EVALUATING.lock().await;
    if !repo.take_up(id).await? {
        return Ok(());
    }
    if !state.config.cms_assistant {
        return repo.fail(id, "the site assistant was switched off").await;
    }
    if let Err(err) = audit(state, &repo, id, evaluating).await {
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

async fn audit(
    state: &AppState,
    repo: &SiteAuditsRepo,
    id: i64,
    evaluating: MutexGuard<'static, ()>,
) -> Result<(), AppError> {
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
    if repo.get(id).await?.status != "running" {
        return Ok(()); // cancelled
    }
    // The guard goes with the task, which outlives a dropped caller.
    let mut findings = tokio::task::spawn_blocking(move || {
        let _evaluating = evaluating;
        rules::audit(&site)
    })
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
    let active = state.themes.get_active().await?;
    let mut shown = layout_menus(state, active.as_ref()).await;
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
            if let Some(layout) = &post.layout {
                menu_slugs(layout, &mut shown);
            }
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

    let menu = menu_urls(state, &shown).await?;
    let tokens = match active {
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

/// Slugs of the menus the theme's and the plugins' layouts render.
async fn layout_menus(state: &AppState, active: Option<&ThemeRow>) -> HashSet<String> {
    let mut shown = HashSet::new();
    if let Some(theme) = active {
        menu_slugs(&theme.layout, &mut shown);
    }
    let theme =
        active.and_then(|t| serde_json::from_value::<vyasa_themes::Layout>(t.layout.clone()).ok());
    for name in PostType::custom_types() {
        // The theme's tree for a type replaces the plugin's, as when rendering.
        if theme.as_ref().and_then(|l| l.type_sections(name)).is_some() {
            continue;
        }
        let layout = state.plugin_surface.type_layout(name).await;
        if let Some(Ok(tree)) = layout.map(serde_json::to_value) {
            menu_slugs(&tree, &mut shown);
        }
    }
    shown
}

/// Where the items of the `shown` menus lead. A menu no layout renders
/// links to nothing a reader sees.
async fn menu_urls(state: &AppState, shown: &HashSet<String>) -> Result<Vec<String>, AppError> {
    let mut urls = Vec::new();
    for found in state.menus.list().await? {
        if shown.contains(&found.slug) {
            let items = state.menus.items(found.id).await?;
            urls.extend(items.into_iter().map(|item| item.url));
        }
    }
    Ok(urls)
}

/// Slugs of the menus the section trees in `tree` render: a `menu` section
/// with no slug renders `main`.
fn menu_slugs(tree: &Value, out: &mut HashSet<String>) {
    match tree {
        Value::Array(items) => items.iter().for_each(|item| menu_slugs(item, out)),
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some("menu") {
                let slug = map
                    .get("settings")
                    .and_then(|settings| settings.get("slug"))
                    .and_then(Value::as_str);
                out.insert(slug.unwrap_or("main").to_owned());
            }
            map.values().for_each(|value| menu_slugs(value, out));
        }
        _ => {}
    }
}

/// The host of `site_url`, with its port where it names one.
pub(crate) async fn hosts(state: &AppState) -> Vec<String> {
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
