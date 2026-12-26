//! Proposals: changes an assistant task offers to a post, a term or an
//! option. Making one writes nothing but the proposal. Accepting it is a
//! normal write by the accepting user, refused when the target moved
//! since the proposal's base; rejecting keeps it with the reason.
//!
//! Who may see, accept or reject is decided by the API's policy.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::PgPool;
use vyasa_common::{slugify, AppError};
use vyasa_db::content_models::PostRow;
use vyasa_db::repo::content_proposals::{moved_base, option_base, post_base, term_base};
use vyasa_db::repo::{
    ContentProposalRow, ContentProposalsRepo, NewContentProposal, OptionsRepo, PostsRepo,
    ProposalGuard, TermsRepo,
};

use crate::block::BlockDocument;
use crate::options::{OptionsService, FULL_ADMINISTRATOR_OPTION_KEYS};
use crate::post::{PostService, UpdatePost};
use crate::taxonomy::TermService;

/// Options written by more than a plain store (redirects, address and
/// CSS rewriting): a proposal does not change them.
const NOT_PROPOSABLE: &[&str] = &["permalink_pattern", "site_url", "custom_css"];

/// A proposal is never the way to change where mail goes, who may register,
/// or a secret: those values would also sit in the proposal's row.
fn proposable_option(key: &str) -> bool {
    !NOT_PROPOSABLE.contains(&key) && !FULL_ADMINISTRATOR_OPTION_KEYS.contains(&key)
}

/// A name or title a change sets must not be blank, a slug must leave
/// something after it is made one: the write would refuse it at accept.
fn named(name: Option<(&str, &str)>, slug: Option<&str>) -> Result<(), AppError> {
    if let Some((what, value)) = name {
        if value.trim().is_empty() {
            return Err(AppError::validation(format!("{what} must not be empty")));
        }
    }
    if slug.is_some_and(|slug| slugify(slug).is_empty()) {
        return Err(AppError::validation("slug must not be empty"));
    }
    Ok(())
}

/// The longest summary or rejection reason kept.
const MAX_TEXT: usize = 2000;

/// The assistant task a proposal came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Writing and editing text.
    Writing,
    /// Search fields and internal links.
    Seo,
    /// The parts of a post that answer engines quote.
    Aeo,
    /// Repairs of accessibility faults.
    Access,
    /// Links and content audits.
    Audit,
    /// Keeping documentation in step with its source.
    DocsSync,
    /// Changes suggested by the site's analytics.
    Analytics,
}

impl TaskKind {
    /// Every task kind.
    pub const ALL: [Self; 7] = [
        Self::Writing,
        Self::Seo,
        Self::Aeo,
        Self::Access,
        Self::Audit,
        Self::DocsSync,
        Self::Analytics,
    ];

    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Writing => "writing",
            Self::Seo => "seo",
            Self::Aeo => "aeo",
            Self::Access => "access",
            Self::Audit => "audit",
            Self::DocsSync => "docs_sync",
            Self::Analytics => "analytics",
        }
    }
}

/// What a proposal would change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A post or page.
    Post(i64),
    /// A category, tag or other term.
    Term(i64),
    /// A site option.
    Option(String),
}

impl Target {
    /// The target a stored proposal names.
    ///
    /// # Errors
    /// [`AppError::Db`] for a row that names none.
    pub fn of(row: &ContentProposalRow) -> Result<Self, AppError> {
        match (row.target_kind.as_str(), row.target_id, &row.target_key) {
            ("post", Some(id), None) => Ok(Self::Post(id)),
            ("term", Some(id), None) => Ok(Self::Term(id)),
            ("option", None, Some(key)) => Ok(Self::Option(key.clone())),
            _ => Err(AppError::db("proposal names no target")),
        }
    }
}

/// The fields of a post a proposal may change. Never the status: a
/// proposal does not publish.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PostChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    excerpt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<Value>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TermChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<Map<String, Value>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionChange {
    value: Value,
}

fn parse<T: serde::de::DeserializeOwned>(change: &Value) -> Result<T, AppError> {
    T::deserialize(change).map_err(|err| AppError::validation(format!("invalid change: {err}")))
}

fn text(what: &str, value: &str) -> Result<String, AppError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > MAX_TEXT {
        return Err(AppError::validation(format!(
            "{what} must be 1 to {MAX_TEXT} characters"
        )));
    }
    Ok(value.to_owned())
}

/// The summary as it is stored.
///
/// # Errors
/// [`AppError::Validation`] for a blank or overlong one.
pub fn check_summary(summary: &str) -> Result<String, AppError> {
    text("summary", summary)
}

/// The part of the check that needs no database: the change has only the
/// fields its target takes, changes something, and names a target a
/// proposal may change. Returns the change in its stored form.
///
/// # Errors
/// [`AppError::Validation`] for any other change.
pub fn check_shape(target: &Target, change: &Value) -> Result<Value, AppError> {
    let stored = match target {
        Target::Post(_) => {
            let change: PostChange = parse(change)?;
            named(
                change.title.as_deref().map(|title| ("title", title)),
                change.slug.as_deref(),
            )?;
            if let Some(content) = &change.content {
                BlockDocument::from_json(content.clone())?.validate()?;
            }
            if change.fields.as_ref().is_some_and(|f| !f.is_object()) {
                return Err(AppError::validation("fields must be a JSON object"));
            }
            serde_json::to_value(change)
        }
        Target::Term(_) => {
            let change: TermChange = parse(change)?;
            named(
                change.name.as_deref().map(|name| ("term name", name)),
                change.slug.as_deref(),
            )?;
            serde_json::to_value(change)
        }
        Target::Option(key) => {
            if !proposable_option(key) {
                return Err(AppError::validation(format!(
                    "a proposal does not change the option {key:?}"
                )));
            }
            serde_json::to_value(parse::<OptionChange>(change)?)
        }
    }
    .map_err(|err| AppError::validation(format!("invalid change: {err}")))?;
    if stored.as_object().is_none_or(Map::is_empty) {
        return Err(AppError::validation("the proposal changes nothing"));
    }
    Ok(stored)
}

/// A proposal to make.
#[derive(Debug)]
pub struct Propose {
    /// What it changes.
    pub target: Target,
    /// The task it came from.
    pub task: TaskKind,
    /// What it does, in words.
    pub summary: String,
    /// The change: `{title, slug, excerpt, content, meta, fields}` for a
    /// post, `{name, slug, meta}` for a term, `{value}` for an option.
    pub change: Value,
    /// [`ProposalService::base`] as read when the change was worked out;
    /// `None` takes the target as it is now.
    pub base: Option<String>,
}

/// The target as it is now: what a reviewer compares a proposal with.
#[derive(Debug, Serialize)]
pub struct Current {
    /// The target's base now.
    pub base: String,
    /// Its values, in the shape of a change.
    pub values: Value,
}

/// Makes, rejects and applies proposals.
#[derive(Clone)]
pub struct ProposalService {
    repo: ContentProposalsRepo,
    posts_repo: PostsRepo,
    terms_repo: TermsRepo,
    options_repo: OptionsRepo,
    posts: PostService,
    terms: TermService,
    options: OptionsService,
}

impl ProposalService {
    /// Builds the service over the services an accept writes through.
    #[must_use]
    pub fn new(
        pool: PgPool,
        posts: PostService,
        terms: TermService,
        options: OptionsService,
    ) -> Self {
        Self {
            repo: ContentProposalsRepo::new(pool.clone()),
            posts_repo: PostsRepo::new(pool.clone()),
            terms_repo: TermsRepo::new(pool.clone()),
            options_repo: OptionsRepo::new(pool),
            posts,
            terms,
            options,
        }
    }

    /// The stored proposals.
    #[must_use]
    pub fn repo(&self) -> &ContentProposalsRepo {
        &self.repo
    }

    /// The target as it is now.
    ///
    /// # Errors
    /// [`AppError::NotFound`] when a post or term is gone.
    pub async fn current(&self, target: &Target) -> Result<Current, AppError> {
        Ok(match target {
            Target::Post(id) => {
                let post = self.posts_repo.get(*id).await?;
                Current {
                    base: post_base(&post),
                    values: serde_json::json!({
                        "title": post.title,
                        "slug": post.slug,
                        "excerpt": post.excerpt,
                        "content": post.content,
                        "meta": post.meta,
                        "fields": post.meta.get("fields"),
                    }),
                }
            }
            Target::Term(id) => {
                let term = self.terms_repo.get(*id).await?;
                Current {
                    base: term_base(&term),
                    values: serde_json::json!({
                        "name": term.name,
                        "slug": term.slug,
                        "meta": term.meta,
                    }),
                }
            }
            Target::Option(key) => {
                let value = self.options_repo.stored(key).await?;
                Current {
                    base: option_base(value.as_ref()),
                    values: serde_json::json!({ "value": value }),
                }
            }
        })
    }

    /// The base a task records when it reads a target.
    ///
    /// # Errors
    /// As [`Self::current`].
    pub async fn base(&self, target: &Target) -> Result<String, AppError> {
        Ok(self.current(target).await?.base)
    }

    /// Stores a pending proposal. Writes nothing else.
    ///
    /// # Errors
    /// [`AppError::Validation`] for a change the target cannot take.
    pub async fn propose(
        &self,
        input: Propose,
        created_by: Option<i64>,
    ) -> Result<ContentProposalRow, AppError> {
        let summary = check_summary(&input.summary)?;
        let change = self.checked(&input.target, &input.change).await?;
        let base = match input.base {
            Some(base) => base,
            None => self.base(&input.target).await?,
        };
        let (kind, id, key) = match &input.target {
            Target::Post(id) => ("post", Some(*id), None),
            Target::Term(id) => ("term", Some(*id), None),
            Target::Option(key) => ("option", None, Some(key.as_str())),
        };
        self.repo
            .create(&NewContentProposal {
                target_kind: kind,
                target_id: id,
                target_key: key,
                task_kind: input.task.as_str(),
                summary: &summary,
                proposal: &change,
                proposal_base: &base,
                created_by,
            })
            .await
    }

    /// The change in its stored form, refused when it could never apply.
    async fn checked(&self, target: &Target, change: &Value) -> Result<Value, AppError> {
        let stored = check_shape(target, change)?;
        match target {
            Target::Post(id) => {
                let post = self.posts_repo.get(*id).await?;
                if stored.get("slug").is_some() && post.post_type.is_hierarchical() {
                    return Err(AppError::validation(
                        "a proposal does not change the address of a page in a tree",
                    ));
                }
                if let Some(fields) = stored.get("fields") {
                    self.posts.check_proposed_fields(&post, fields).await?;
                }
            }
            Target::Term(id) => {
                self.terms_repo.get(*id).await?;
            }
            Target::Option(key) => {
                let change: OptionChange = parse(&stored)?;
                self.options
                    .validate_with_lookups(key, &change.value)
                    .await?;
            }
        }
        Ok(stored)
    }

    /// Rejects a pending proposal; it is kept with the reason.
    ///
    /// # Errors
    /// [`AppError::Conflict`] when already decided.
    pub async fn reject(
        &self,
        id: i64,
        reason: &str,
        by: i64,
    ) -> Result<ContentProposalRow, AppError> {
        let reason = text("reason", reason)?;
        self.repo.reject(id, &reason, by).await
    }

    /// Writes a pending proposal as `by`, who the caller has checked may
    /// write its target. The write and the proposal's new status commit
    /// together.
    ///
    /// # Errors
    /// [`AppError::Conflict`] when the target moved since the base or the
    /// proposal was already decided; otherwise as the target's own update.
    ///
    /// Returns the post as this write committed it, for a post target.
    pub async fn accept(
        &self,
        row: &ContentProposalRow,
        by: i64,
    ) -> Result<Option<PostRow>, AppError> {
        if row.status != "pending" {
            return Err(AppError::conflict("this proposal was already decided"));
        }
        let target = Target::of(row)?;
        // What may be proposed can narrow after a row was stored.
        check_shape(&target, &row.proposal)?;
        // Checked again inside the write's transaction; here so a moved
        // target is refused before anything else is looked at.
        if self.base(&target).await? != row.proposal_base {
            return Err(moved_base());
        }
        let guard = ProposalGuard {
            proposal_id: row.id,
            base: row.proposal_base.clone(),
            decided_by: by,
        };
        match target {
            Target::Post(id) => {
                let change: PostChange = parse(&row.proposal)?;
                let content = change.content.map(BlockDocument::from_json).transpose()?;
                let input = UpdatePost {
                    title: change.title,
                    slug: change.slug,
                    excerpt: change.excerpt,
                    content,
                    meta: change.meta.map(Value::Object),
                    fields: change.fields,
                    ..UpdatePost::default()
                };
                return Ok(Some(
                    self.posts.update_for_proposal(id, input, &guard).await?,
                ));
            }
            Target::Term(id) => {
                let change: TermChange = parse(&row.proposal)?;
                self.terms
                    .update_for_proposal(
                        id,
                        change.name.as_deref(),
                        change.slug.as_deref(),
                        change.meta.map(Value::Object),
                        &guard,
                    )
                    .await?;
            }
            Target::Option(key) => {
                let change: OptionChange = parse(&row.proposal)?;
                self.options
                    .put_for_proposal(&key, change.value, &guard)
                    .await?;
            }
        }
        Ok(None)
    }
}
