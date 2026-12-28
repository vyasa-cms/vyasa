//! The job that finds links a changed docs version broke.
//!
//! It reads the docs bundle channels and the docs plugin's entries, compares
//! them with what the last good run saw, and notes each link that stopped
//! opening. It changes nothing on the site. No model is used.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use vyasa_ai::docs_sync::links::{
    entry_redirect, findings, lands, still_opens, words, Broken, Change, DocPage, Finding, Holder,
    Version,
};
use vyasa_common::AppError;
use vyasa_core::docs_bundles::cache::{Cache, Lookup};
use vyasa_core::BlockDocument;
use vyasa_db::repo::content_proposals::post_base;
use vyasa_db::repo::{DocsSyncsRepo, ManagedRepo, NewDocsSyncFinding, PostsRepo, SiteAuditsRepo};

use crate::policy::PublicTypes;
use crate::state::AppState;

/// The job kind.
pub const JOB_KIND: &str = "docs_sync";

/// The docs plugin's content type and address.
const PLUGIN_TYPE: &str = "doc";
const PLUGIN_BASE: &str = "/docs";
/// Reading stops here: the run's lease ends soon after.
const READ_FOR: Duration = Duration::from_mins(7);
/// Entries read at a time.
const BATCH: i64 = 100;

/// Runs in this process, one after the other.
static RUNNING: Mutex<()> = Mutex::const_new(());

/// Runs docs sync `id` if it is still waiting.
///
/// # Errors
/// Returns [`AppError`] when its state cannot be read or written.
pub async fn run(state: &AppState, id: i64) -> Result<(), AppError> {
    let repo = DocsSyncsRepo::new(state.pool.clone());
    // Given a second time: return without waiting. The first worker may only
    // have outlived its lease; if it is gone, the next start fails the stale run.
    if !repo.is_waiting(id).await? {
        return Ok(());
    }
    let _running = RUNNING.lock().await;
    if !repo.take_up(id).await? {
        return Ok(());
    }
    if !state.config.cms_assistant {
        return repo.fail(id, "the site assistant was switched off").await;
    }
    if let Err(err) = sync(state, &repo, id).await {
        tracing::warn!(sync = id, "docs sync failed: {err}");
        repo.fail(id, "the docs sync could not finish").await?;
    }
    Ok(())
}

/// The docs versions that changed, and what to remember of them.
#[derive(Default)]
struct Compared {
    changes: Vec<Change>,
    /// Versions to store: new, or changed.
    seen: Vec<(String, Value)>,
    /// Addresses no longer served.
    gone: Vec<String>,
}

/// The docs as served now.
#[derive(Default)]
struct Served {
    /// By address.
    versions: BTreeMap<String, Version>,
    /// Addresses served that could not be read: nothing is known of them.
    unread: HashSet<String>,
    /// What an older bundle of a channel held, for a first run.
    previous: BTreeMap<String, Version>,
    /// The address of each product's latest channel.
    latest: HashMap<String, String>,
}

impl Served {
    /// The links `changes` broke that the site no longer opens: see
    /// [`findings`], [`still_opens`] and [`lands`].
    fn broken<'a>(
        &self,
        changes: &[Change],
        hosts: &[String],
        entries: impl IntoIterator<Item = (i64, &'a BlockDocument)>,
        menu: impl IntoIterator<Item = (i64, &'a str)>,
        now: chrono::DateTime<Utc>,
    ) -> Vec<Finding> {
        let unread = || self.unread.iter().map(String::as_str);
        let latest = || self.latest.values().map(String::as_str);
        let lands = |to: &str| lands(self.versions.values(), unread(), latest(), hosts, to);
        let mut found = findings(changes, hosts, entries, menu, now, lands);
        found.retain(|finding| {
            !still_opens(
                self.versions.values(),
                unread(),
                latest(),
                hosts,
                &finding.href,
            )
        });
        found
    }
}

async fn sync(state: &AppState, repo: &DocsSyncsRepo, id: i64) -> Result<(), AppError> {
    let started = Instant::now();
    let now = Utc::now();
    let (stored, unreadable) = last_seen(repo).await?;
    let mut served = Served::default();
    let plugin = plugin_version(state, repo, id, started, now).await?;
    if let Some(version) = plugin {
        served.versions.insert(version.base.clone(), version);
    }
    bundle_versions(state, &stored, &mut served).await?;
    // Cancelled, or out of time: a part of the docs must not be compared.
    if stopped(repo, id, started).await? {
        return Ok(());
    }
    let compared = compare(&stored, &served)?;

    let mut found = Vec::new();
    let mut entries = 0;
    if !compared.changes.is_empty() {
        let types = PublicTypes::load(&state.plugin_surface, &state.pool).await;
        let hosts = crate::site_audit::hosts(state).await;
        let posts = PostsRepo::new(state.pool.clone());
        let managed = ManagedRepo::new(state.pool.clone());
        let mut after = 0;
        loop {
            if stopped(repo, id, started).await? {
                return Ok(());
            }
            let rows = posts.published_after(after, BATCH).await?;
            let last = i64::try_from(rows.len()).is_ok_and(|len| len < BATCH);
            after = rows.last().map_or(after, |post| post.id);
            let ids: Vec<i64> = rows.iter().map(|post| post.id).collect();
            // A plugin's entry is the plugin's to fix.
            let locked: HashSet<i64> = managed
                .locked_among(&ids)
                .await?
                .into_iter()
                .map(|(post, ..)| post)
                .collect();
            let mut documents = Vec::new();
            let mut hashes = HashMap::new();
            for post in rows {
                if !types.opens(post.post_type)
                    || post.password_hash.is_some()
                    || locked.contains(&post.id)
                {
                    continue;
                }
                let hash = post_base(&post);
                // One unreadable document must not fail the whole run.
                let Ok(document) = BlockDocument::from_json(post.content) else {
                    tracing::warn!(post = post.id, "docs sync skipped an unreadable document");
                    continue;
                };
                hashes.insert(post.id, hash);
                documents.push((post.id, document));
            }
            entries += documents.len();
            let read = documents.iter().map(|(id, document)| (*id, document));
            for finding in served.broken(&compared.changes, &hosts, read, [], now) {
                found.push(row(finding, &hashes)?);
            }
            if last {
                break;
            }
        }
        let mut items = Vec::new();
        for menu in state.menus.list().await? {
            items.extend(state.menus.items(menu.id).await?);
        }
        let menu = items.iter().map(|item| (item.id, item.url.as_str()));
        for finding in served.broken(&compared.changes, &hosts, [], menu, now) {
            found.push(row(finding, &HashMap::new())?);
        }
    }
    // The last entries and the menus may have run past the limit.
    if stopped(repo, id, started).await? {
        return Ok(());
    }
    let changes = i32::try_from(compared.changes.len()).unwrap_or(i32::MAX);
    let entries = i32::try_from(entries).unwrap_or(i32::MAX);
    let note = if unreadable {
        Some("some stored docs versions could not be read and were taken again")
    } else if served.unread.is_empty() {
        None
    } else {
        Some("some docs channels could not be read and were not compared")
    };
    repo.finish(
        id,
        changes,
        entries,
        &found,
        &compared.seen,
        &compared.gone,
        note,
    )
    .await
}

/// The versions the last good run stored, and whether one could not be read.
async fn last_seen(repo: &DocsSyncsRepo) -> Result<(BTreeMap<String, Version>, bool), AppError> {
    let mut stored = BTreeMap::new();
    let mut unreadable = false;
    for (base, version) in repo.versions().await? {
        match serde_json::from_value::<Version>(version) {
            Ok(version) => {
                stored.insert(base, version);
            }
            Err(err) => {
                unreadable = true;
                tracing::warn!(base, "docs sync dropped a stored version: {err}");
            }
        }
    }
    Ok((stored, unreadable))
}

/// Whether run `id` must end here: it was cancelled, or it has read for too
/// long and is now failed. A part of the site is not a report: what changed
/// stays for the next run.
async fn stopped(repo: &DocsSyncsRepo, id: i64, started: Instant) -> Result<bool, AppError> {
    if repo.get(id).await?.status != "running" {
        return Ok(true);
    }
    if started.elapsed() > READ_FOR {
        repo.fail(id, "the site is too large to read in one run")
            .await?;
        return Ok(true);
    }
    Ok(false)
}

fn row(finding: Finding, hashes: &HashMap<i64, String>) -> Result<NewDocsSyncFinding, AppError> {
    let (post_id, menu_item_id, block) = match finding.holder {
        Holder::Entry { id, block } => (Some(id), None, block),
        Holder::Menu { item } => (None, Some(item), Vec::new()),
    };
    let (kind, target) = match finding.broken {
        Broken::Moved { to } => ("moved_link", Some(to)),
        Broken::Gone => ("gone_link", None),
    };
    Ok(NewDocsSyncFinding {
        kind,
        post_id,
        menu_item_id,
        block: serde_json::to_value(block)
            .map_err(|err| AppError::internal_msg(format!("docs finding: {err}")))?,
        flag: finding.flag,
        href: finding.href,
        link_text: finding.text,
        target,
        read_hash: post_id.and_then(|id| hashes.get(&id).cloned()),
    })
}

/// What changed between what was `stored` and what is `served`.
fn compare(stored: &BTreeMap<String, Version>, served: &Served) -> Result<Compared, AppError> {
    let mut out = Compared::default();
    for (base, version) in &served.versions {
        let before = stored.get(base).or_else(|| served.previous.get(base));
        if let Some(before) = before.filter(|before| *before != version) {
            out.changes.push(Change {
                before: before.clone(),
                after: Some(version.clone()),
            });
        }
        if stored.get(base) != Some(version) {
            let version = serde_json::to_value(version)
                .map_err(|err| AppError::internal_msg(format!("docs version: {err}")))?;
            out.seen.push((base.clone(), version));
        }
    }
    for (base, before) in stored {
        if served.versions.contains_key(base) || served.unread.contains(base) {
            continue;
        }
        // A channel that is no longer served: its product's latest takes its
        // place.
        let latest = product(base).and_then(|product| served.latest.get(product));
        // Nothing is known of what took its place: keep it for a later run.
        if latest.is_some_and(|latest| served.unread.contains(latest)) {
            continue;
        }
        let after = latest.and_then(|latest| served.versions.get(latest));
        out.changes.push(Change {
            before: before.clone(),
            after: after.cloned(),
        });
        out.gone.push(base.clone());
    }
    Ok(out)
}

/// The product of a bundle channel's address, `/docs/{product}/{slug}`.
fn product(base: &str) -> Option<&str> {
    let rest = base.strip_prefix("/docs/")?;
    rest.split_once('/').map(|(product, _)| product)
}

/// The docs plugin's published entries and the redirects below `/docs` as one
/// version, or `None` without either. Its older versions are pages below it. A password-protected
/// page still opens, so it is a page, without its words.
async fn plugin_version(
    state: &AppState,
    repo: &DocsSyncsRepo,
    id: i64,
    started: Instant,
    now: DateTime<Utc>,
) -> Result<Option<Version>, AppError> {
    let types = PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let pattern = crate::permalinks::pattern(state).await;
    let posts = PostsRepo::new(state.pool.clone());
    let mut pages = Vec::new();
    let mut after = 0;
    loop {
        if stopped(repo, id, started).await? {
            return Ok(None);
        }
        let rows = posts
            .published_of_type_after(PLUGIN_TYPE, after, BATCH)
            .await?;
        let last = i64::try_from(rows.len()).is_ok_and(|len| len < BATCH);
        after = rows.last().map_or(after, |post| post.id);
        for post in rows {
            if !types.opens(post.post_type) {
                continue;
            }
            let address = pattern.path_for(&post);
            let Some(path) = below(&address) else {
                continue;
            };
            let text = match post.password_hash {
                Some(_) => String::new(),
                None => BlockDocument::from_json(post.content)
                    .map(|document| words(&document, now))
                    .unwrap_or_default(),
            };
            pages.push(DocPage {
                path,
                title: post.title,
                text,
            });
        }
        if last {
            break;
        }
    }
    pages.sort_by(|a, b| a.path.cmp(&b.path));
    let hosts = crate::site_audit::hosts(state).await;
    let mut redirects: Vec<(String, String)> = SiteAuditsRepo::new(state.pool.clone())
        .redirects()
        .await?
        .into_iter()
        .filter_map(|(from, to)| {
            let (from, to) = entry_redirect(&hosts, &from, to)?;
            Some((below(&from)?, below(&to).unwrap_or(to)))
        })
        .collect();
    // With no entry left, a redirect still opens its old address.
    if pages.is_empty() && redirects.is_empty() {
        return Ok(None);
    }
    redirects.sort();
    Ok(Some(Version {
        base: PLUGIN_BASE.to_owned(),
        pages,
        redirects,
    }))
}

/// The path of `address` below `/docs`, without slashes at its ends.
fn below(address: &str) -> Option<String> {
    let rest = address.strip_prefix(PLUGIN_BASE)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_matches('/').to_owned())
}

/// Adds every served docs bundle channel to `served`.
async fn bundle_versions(
    state: &AppState,
    stored: &BTreeMap<String, Version>,
    served: &mut Served,
) -> Result<(), AppError> {
    let Some(bundles) = state.docs_bundles.as_ref() else {
        // Without the cache nothing is known of any channel.
        served.unread.extend(
            stored
                .keys()
                .filter(|base| product(base).is_some())
                .cloned(),
        );
        return Ok(());
    };
    let (_, rows) = bundles.repo.channels_at_version().await?;
    for channel in rows {
        let base = format!("{PLUGIN_BASE}/{}/{}", channel.product, channel.slug);
        let Some(active) = channel.active_bundle.clone() else {
            continue;
        };
        if channel.latest {
            served.latest.insert(channel.product.clone(), base.clone());
        }
        let Some(version) = read_bundle(&bundles.cache, &base, active).await? else {
            served.unread.insert(base);
            continue;
        };
        served.versions.insert(base.clone(), version);
        let previous = channel
            .previous_bundle
            .filter(|_| !stored.contains_key(&base));
        if let Some(previous) = previous {
            if let Some(version) = read_bundle(&bundles.cache, &base, previous).await? {
                served.previous.insert(base, version);
            }
        }
    }
    Ok(())
}

/// An unpacked bundle as a version; `None` when this server does not hold it.
async fn read_bundle(
    cache: &std::sync::Arc<Cache>,
    base: &str,
    bundle: String,
) -> Result<Option<Version>, AppError> {
    let cache = std::sync::Arc::clone(cache);
    let base = base.to_owned();
    tokio::task::spawn_blocking(move || {
        if !cache.is_unpacked(&bundle) {
            return Ok(None);
        }
        let index = cache.index(&bundle)?;
        let mut paths: Vec<&str> = index.pages().collect();
        paths.sort_unstable();
        let mut pages = Vec::with_capacity(paths.len());
        for path in paths {
            let Lookup::Page(page) = cache.lookup(&bundle, path)? else {
                continue;
            };
            let title = page.meta.get("title").and_then(Value::as_str);
            pages.push(DocPage {
                path: path.to_owned(),
                title: title.unwrap_or_default().to_owned(),
                text: hex::encode(Sha256::digest(page.html.as_bytes())),
            });
        }
        let redirects = index
            .redirects()
            // A bundle's targets are inside its version, slash or not.
            .map(|(from, to)| (from.to_owned(), to.trim_start_matches('/').to_owned()))
            .collect();
        Ok(Some(Version {
            base,
            pages,
            redirects,
        }))
    })
    .await
    .map_err(|err| AppError::internal_msg(format!("docs bundle task: {err}")))?
}
