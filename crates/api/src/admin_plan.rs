//! Checks an administration plan against the site as it is now, for the person
//! who asks for it. It reads only what the plan names and changes nothing.
//!
//! The rules are in [`vyasa_core::admin_plan`]. This module loads what they
//! need, and asks `policy` which entries the person may edit. [`run`] carries
//! out a plan its owner has accepted.

#![cfg_attr(
    not(test),
    expect(dead_code, reason = "the routes that use it are not written yet")
)]

use std::collections::{BTreeMap, BTreeSet};

use vyasa_common::AppError;
use vyasa_core::admin_plan::{
    self, Action, Checked, CommentItem, Kind, PostItem, Refusal, Site, TermItem, TermRef,
};
use vyasa_core::content::fields::ContentFieldsService;
use vyasa_core::options::OptionsService;
use vyasa_db::content_models::{PostRow, PostStatus, Taxonomy};
use vyasa_db::repo::{CommentsRepo, ManagedRepo, PostsRepo, TermsRepo};

use crate::error::{ApiError, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::state::AppState;

pub mod run;
#[cfg(test)]
mod tests;

/// What `steps` would do if `principal` ran them now, or why they are refused.
///
/// # Errors
/// Only when something could not be read. A plan that may not run is a
/// [`Refusal`].
pub async fn check(
    state: &AppState,
    principal: &Principal,
    steps: &[Action],
) -> ApiResult<Result<Checked, Refusal>> {
    if let Err(refusal) = admin_plan::limits(steps) {
        return Ok(Err(refusal));
    }
    let site = load(state, principal, steps).await?;
    Ok(admin_plan::check(&site, steps))
}

async fn load(state: &AppState, principal: &Principal, steps: &[Action]) -> ApiResult<Site> {
    let mut rows = Vec::new();
    let mut forbidden_posts = BTreeSet::new();
    for id in admin_plan::post_ids(steps) {
        match policy::post_for_edit(state, principal, id).await {
            Ok(row) => rows.push(row),
            Err(ApiError(AppError::NotFound { .. })) => {}
            Err(ApiError(AppError::Forbidden { .. })) => {
                forbidden_posts.insert(id);
            }
            Err(other) => return Err(other),
        }
    }

    let mut comments = BTreeMap::new();
    let repo = CommentsRepo::new(state.pool.clone());
    for id in admin_plan::comment_ids(steps) {
        match repo.get(id).await {
            Ok(row) => {
                let item = CommentItem {
                    author: row.author_name,
                    text: row.content,
                    status: row.status,
                };
                comments.insert(id, item);
            }
            Err(AppError::NotFound { .. }) => {}
            Err(other) => return Err(other.into()),
        }
    }

    Ok(Site {
        posts: posts(state, steps, rows).await?,
        forbidden_posts,
        terms: terms(state).await?,
        comments,
        rights: policy::plan_rights(principal),
        now: chrono::Utc::now(),
        zone: zone(state).await?,
    })
}

/// The time zone of the site.
async fn zone(state: &AppState) -> Result<chrono_tz::Tz, AppError> {
    Ok(OptionsService::new(state.options.clone())
        .string_option("timezone")
        .await?
        .parse()
        .unwrap_or(chrono_tz::UTC))
}

/// The entries of a plan with everything the rules ask about them.
async fn posts(
    state: &AppState,
    steps: &[Action],
    rows: Vec<PostRow>,
) -> Result<BTreeMap<i64, PostItem>, AppError> {
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    let made_public: BTreeSet<i64> = steps
        .iter()
        .filter(|step| step.makes_public())
        .flat_map(|step| step.posts().iter().copied())
        .collect();

    let mut managed: BTreeMap<i64, String> = ManagedRepo::new(state.pool.clone())
        .locked_among(&ids)
        .await?
        .into_iter()
        .map(|(id, plugin, edit_url)| (id, managed_by(&plugin, &edit_url)))
        .collect();

    let mut filed: BTreeMap<i64, BTreeSet<TermRef>> = BTreeMap::new();
    for (post, term) in TermsRepo::new(state.pool.clone())
        .terms_for_posts(&ids)
        .await?
    {
        if kind(term.taxonomy).is_some() {
            filed.entry(post).or_default().insert(TermRef::Id(term.id));
        }
    }

    let mut items = BTreeMap::new();
    for row in rows {
        let missing_fields = if made_public.contains(&row.id) {
            missing_fields(state, &row).await?
        } else {
            None
        };
        let slug_taken =
            row.status == PostStatus::Trash && address_in_use(state, &row, &ids).await?;
        let item = PostItem {
            post_type: row.post_type,
            title: row.title,
            slug: row.slug,
            status: row.status,
            sticky: row.sticky,
            scheduled_for: row
                .scheduled_for
                .filter(|_| row.status == PostStatus::Scheduled),
            terms: filed.remove(&row.id).unwrap_or_default(),
            managed: managed.remove(&row.id),
            missing_fields,
            slug_taken,
        };
        items.insert(row.id, item);
    }
    Ok(items)
}

/// The required fields that are empty, in the words an editor sees.
async fn missing_fields(state: &AppState, row: &PostRow) -> Result<Option<String>, AppError> {
    let values = row
        .meta
        .get("fields")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    match ContentFieldsService::new(state.pool.clone())
        .check_required(row.post_type, &values)
        .await
    {
        Ok(()) => Ok(None),
        Err(AppError::Validation { message }) => Ok(Some(message)),
        Err(other) => Err(other),
    }
}

/// Whether an entry outside the plan has the address of `row`. Entries of a
/// type with parents may share the last part of their address.
async fn address_in_use(state: &AppState, row: &PostRow, plan: &[i64]) -> Result<bool, AppError> {
    if row.post_type.is_hierarchical() {
        return Ok(false);
    }
    match PostsRepo::new(state.pool.clone())
        .get_by_slug(row.post_type, &row.slug)
        .await
    {
        Ok(other) => Ok(!plan.contains(&other.id)),
        Err(AppError::NotFound { .. }) => Ok(false),
        Err(other) => Err(other),
    }
}

async fn terms(state: &AppState) -> Result<BTreeMap<i64, TermItem>, AppError> {
    let rows = TermsRepo::new(state.pool.clone()).list(None, true).await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let item = TermItem {
                kind: kind(row.term.taxonomy)?,
                name: row.term.name,
                slug: row.term.slug,
                parent: row.term.parent_id.map(TermRef::Id),
                posts: row.post_count,
            };
            Some((row.term.id, item))
        })
        .collect())
}

fn kind(taxonomy: Taxonomy) -> Option<Kind> {
    match taxonomy {
        Taxonomy::Category => Some(Kind::Category),
        Taxonomy::Tag => Some(Kind::Tag),
        Taxonomy::Custom(_) => None,
    }
}

fn managed_by(plugin: &str, edit_url: &str) -> String {
    if edit_url.is_empty() {
        format!(
            "it is synced by the plugin “{plugin}”; change it at its source, \
             or detach it to edit it here"
        )
    } else {
        format!(
            "it is synced by the plugin “{plugin}”; edit it at {edit_url}, \
             or detach it to edit it here"
        )
    }
}
