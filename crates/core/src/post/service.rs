//! Post domain service: lifecycle rules over the block format.

use vyasa_common::{slugify, AppError};
use vyasa_db::content_models::{PostRow, PostStatus, PostType};
use vyasa_db::repo::ProposalGuard;
use vyasa_db::repo::{NewPost, PostFilter, PostUpdate, PostsRepo, TreeSnapshot};

use crate::block::BlockDocument;
use crate::content::ContentFieldsService;
use crate::events;
use crate::post::hierarchy;
use crate::post::status as post_status;
use crate::post::token;

// Re-export transition helpers for tests.
pub use crate::post::status::{ensure_transition, transition_allowed};

/// Event prepared inside a caller-owned transaction, emitted after commit.
#[derive(Debug, Clone)]
pub enum DeferredPostEvent {
    /// Entry transitioned to published (or was created published).
    Published {
        /// Entry id.
        id: i64,
        /// Entry author id.
        author_id: i64,
    },
    /// Entry moved into trash.
    Trashed {
        /// Entry id.
        id: i64,
        /// Whether the entry was published immediately before being trashed.
        was_public: bool,
        /// Committed public path (or slug) immediately before trashing.
        prior_public_path: Option<String>,
    },
    /// Entry left trash without becoming published.
    Restored {
        /// Entry id.
        id: i64,
    },
    /// Entry left trash to draft while also rewriting content/fields, so both
    /// restoration and update listeners receive the change after commit.
    RestoredAndUpdated {
        /// Entry id.
        id: i64,
        /// Whether listing-visible fields changed.
        listing_changed: bool,
    },
    /// Entry updated in place (or created as non-published).
    Updated {
        /// Entry id.
        id: i64,
        /// Whether the entry was published immediately before the update.
        was_public: bool,
        /// Committed public path (or slug) immediately before the update.
        prior_public_path: Option<String>,
        /// Whether listing-visible fields changed.
        listing_changed: bool,
    },
    /// Primary entry event paired with published descendant path rewrites
    /// (`listing_changed: false` so listing discovery runs once per save).
    WithDescendants {
        /// Primary event for the updated entry.
        primary: Box<DeferredPostEvent>,
        /// Moved published descendants as `(id, prior_public_path)`.
        descendants: Vec<(i64, Option<String>)>,
    },
}

impl DeferredPostEvent {
    /// Broadcasts the prepared event after its transaction has committed.
    pub fn emit(self) {
        match self {
            Self::Published { id, author_id } => events::emit_published(id, author_id),
            Self::Trashed {
                id,
                was_public,
                prior_public_path,
            } => events::emit_trashed(id, was_public, prior_public_path),
            Self::Restored { id } => events::emit_restored(id),
            Self::RestoredAndUpdated {
                id,
                listing_changed,
            } => {
                events::emit_restored(id);
                events::emit_updated_with_listing(id, false, None, listing_changed);
            }
            Self::Updated {
                id,
                was_public,
                prior_public_path,
                listing_changed,
            } => events::emit_updated_with_listing(
                id,
                was_public,
                prior_public_path,
                listing_changed,
            ),
            Self::WithDescendants {
                primary,
                descendants,
            } => {
                primary.emit();
                for (id, prior_public_path) in descendants {
                    events::emit_updated_with_listing(id, true, prior_public_path, false);
                }
            }
        }
    }
}

/// Post lifecycle operations.
#[derive(Clone, Debug)]
pub struct PostService {
    posts: PostsRepo,
    terms: vyasa_db::repo::TermsRepo,
    fields: ContentFieldsService,
}

/// Input for creating a post.
pub struct CreatePost {
    /// Content type (post/page/block).
    pub post_type: PostType,
    /// Initial status (default draft).
    pub status: PostStatus,
    /// Title (required, used for slug default).
    pub title: String,
    /// Desired slug (slugified; derived from title when `None`).
    pub slug: Option<String>,
    /// Block content (validated).
    pub content: BlockDocument,
    /// Optional excerpt.
    pub excerpt: Option<String>,
    /// Author id.
    pub author_id: i64,
    /// Optional parent id.
    pub parent_id: Option<i64>,
    /// Optional scheduled time (required when status is scheduled).
    pub scheduled_for: Option<chrono::DateTime<chrono::Utc>>,
    /// Optional password for private posts (hashed with argon2).
    pub password: Option<String>,
    /// Optional term ids to assign (replace-set).
    pub term_ids: Option<Vec<i64>>,
    /// Section tree composing this entry, when it has one.
    ///
    /// Opaque here: sections are a theme concept and this crate sits below
    /// the theme crate, so the caller validates the tree before handing it
    /// over. Stored verbatim.
    pub layout: Option<serde_json::Value>,
    /// Order among siblings of a hierarchical type; `None` appends.
    pub position: Option<i32>,
}

/// Input for updating a post; `None` fields keep current values.
#[derive(Default)]
pub struct UpdatePost {
    /// New status.
    pub status: Option<PostStatus>,
    /// New title.
    pub title: Option<String>,
    /// New slug.
    pub slug: Option<String>,
    /// New content.
    pub content: Option<BlockDocument>,
    /// New excerpt.
    pub excerpt: Option<String>,
    /// New scheduled time.
    pub scheduled_for: Option<chrono::DateTime<chrono::Utc>>,
    /// Drop the schedule. `scheduled_for: None` means "keep", so
    /// unscheduling needs its own word.
    pub clear_schedule: bool,
    /// New password (`None` keeps, `Some("")` clears, `Some(pwd)` sets).
    pub password: Option<String>,
    /// New term ids (`None` keeps, `Some(ids)` replaces).
    pub term_ids: Option<Vec<i64>>,
    /// Free-form metadata (SEO fields and the like); `None` keeps it.
    pub meta: Option<serde_json::Value>,
    /// New custom field values (a JSON object keyed by field key),
    /// validated and replacing the stored ones; `None` keeps them. The
    /// only way values are written: a `fields` key inside `meta` is
    /// ignored.
    pub fields: Option<serde_json::Value>,
    /// New section tree; `None` keeps the current one, an empty array
    /// clears it so the entry renders through its theme template again.
    /// Opaque and caller-validated, as on [`CreatePost`].
    pub layout: Option<serde_json::Value>,
    /// New parent: `None` keeps, `Some(None)` moves to the root.
    pub parent_id: Option<Option<i64>>,
    /// New position among siblings (hierarchical types only).
    pub position: Option<i32>,
}

impl PostService {
    /// Creates a service over the posts repository.
    #[must_use]
    pub fn new(posts: PostsRepo) -> Self {
        let terms = vyasa_db::repo::TermsRepo::new(posts.pool().clone());
        Self::with_terms(posts, terms)
    }

    /// Creates a service over the given repositories (for term-aware tests).
    #[must_use]
    pub fn with_terms(posts: PostsRepo, terms: vyasa_db::repo::TermsRepo) -> Self {
        let fields = ContentFieldsService::new(posts.pool().clone());
        Self {
            posts,
            terms,
            fields,
        }
    }

    /// Creates a post: validates content, derives a unique slug, inserts.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Validation`] for empty titles, invalid blocks,
    /// scheduling mistakes, or publishing or scheduling an entry whose
    /// type has required fields; [`AppError::Db`] on database failure.
    pub async fn create(&self, input: CreatePost) -> Result<PostRow, AppError> {
        self.create_with_fields(input, None).await
    }

    /// Creates a post with custom field values (`meta.fields`), checked
    /// by [`ContentFieldsService::validate_values`]; a published or
    /// scheduled entry also needs every required field.
    ///
    /// # Errors
    ///
    /// As [`PostService::create`], and [`AppError::Validation`] naming
    /// each field (`fields.<key>: …`) whose value is refused or missing.
    #[allow(clippy::too_many_lines)]
    pub async fn create_with_fields(
        &self,
        input: CreatePost,
        fields: Option<serde_json::Value>,
    ) -> Result<PostRow, AppError> {
        let title = input.title.trim().to_string();
        if title.is_empty() {
            return Err(AppError::validation("title must not be empty"));
        }
        input.content.validate()?;
        if input.status == PostStatus::Scheduled && input.scheduled_for.is_none() {
            return Err(AppError::validation("scheduled posts need scheduled_for"));
        }
        if input.status == PostStatus::Private && input.password.is_some() {
            // Validate password length if provided for private creation.
            if let Some(pwd) = &input.password {
                if !pwd.is_empty() && pwd.len() < 8 {
                    return Err(AppError::validation(
                        "password must be at least 8 characters",
                    ));
                }
            }
        }
        let base_slug = match &input.slug {
            Some(slug) => {
                let slug = slugify(slug);
                if slug.is_empty() {
                    return Err(AppError::validation("slug must not be empty"));
                }
                slug
            }
            None => slugify(&title),
        };
        let base_slug = if base_slug.is_empty() {
            format!("post-{}", vyasa_common::next_id_i64())
        } else {
            base_slug
        };
        let password_hash = match input.password {
            Some(pwd) if !pwd.is_empty() => Some(crate::user::password::hash_password(&pwd)?),
            _ => None,
        };
        // Terms are checked before anything is written, so a bad id is a
        // clean 404 and never leaves a post behind without its terms.
        let term_ids = match input.term_ids {
            Some(ids) => Some(self.checked_term_ids(ids).await?),
            None => None,
        };
        let values = match &fields {
            Some(raw) => {
                self.fields
                    .validate_values(input.post_type, raw, None)
                    .await?
            }
            None => serde_json::Map::new(),
        };
        if publishes(input.status) {
            self.fields.check_required(input.post_type, &values).await?;
        }
        let meta = if values.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::json!({ "fields": values })
        };

        let (path_prefix, position) = if input.post_type.is_hierarchical() {
            self.placement(input.post_type, input.parent_id, &base_slug, input.position)
                .await?
        } else {
            (None, 0)
        };

        let published_at = (input.status == PostStatus::Published).then(chrono::Utc::now);
        let content = input.content.to_json();
        // The repo probes for a free slug and inserts in one transaction,
        // serialised per (type, base slug), so same-title creates take
        // turns. A writer outside that lock (an update renaming a slug, a
        // create from another base that lands on one of our suffixes) can
        // still win the slug; the unique index turns that into a Conflict
        // and the create probes again.
        let mut attempt = 0;
        let row = loop {
            attempt += 1;
            let result = self
                .posts
                .insert_with_unique_slug(
                    &NewPost {
                        id: vyasa_common::next_id_i64(),
                        post_type: input.post_type,
                        status: input.status,
                        slug: base_slug.clone(),
                        title: title.clone(),
                        content: content.clone(),
                        excerpt: input.excerpt.clone(),
                        author_id: input.author_id,
                        parent_id: input.parent_id,
                        meta: meta.clone(),
                        published_at,
                        scheduled_for: input.scheduled_for,
                        password_hash: password_hash.clone(),
                        layout: input.layout.clone(),
                        position,
                        path_prefix: path_prefix.clone(),
                    },
                    term_ids.as_deref(),
                )
                .await;
            match result {
                Err(AppError::Conflict { .. }) if attempt < SLUG_ATTEMPTS => {}
                other => break other?,
            }
        };
        if row.status == PostStatus::Published {
            events::emit_published(row.id, row.author_id);
        } else {
            events::emit_updated(row.id, false, None);
        }
        Ok(row)
    }

    /// Creates a plugin-managed entry on a caller-owned transaction, using
    /// pre-validated `meta` and `term_ids` (already verified by the caller
    /// before starting `tx` so a single-connection pool never deadlocks).
    ///
    /// Returns the created row and a [`DeferredPostEvent`] for the caller to
    /// emit after committing `tx`.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Validation`] for empty titles, invalid blocks,
    /// empty slugs, or invalid hierarchy placement; [`AppError::Conflict`] or
    /// [`AppError::Db`] on database failure.
    #[allow(clippy::too_many_lines)]
    pub async fn create_managed_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        input: CreatePost,
        meta: serde_json::Value,
    ) -> Result<(PostRow, DeferredPostEvent), AppError> {
        let title = input.title.trim().to_string();
        if title.is_empty() {
            return Err(AppError::validation("title must not be empty"));
        }
        input.content.validate()?;
        if !meta.is_object() {
            return Err(AppError::validation("meta must be a JSON object"));
        }
        if input.status == PostStatus::Scheduled && input.scheduled_for.is_none() {
            return Err(AppError::validation("scheduled posts need scheduled_for"));
        }
        if input.status == PostStatus::Private {
            if let Some(pwd) = &input.password {
                if !pwd.is_empty() && pwd.len() < 8 {
                    return Err(AppError::validation(
                        "password must be at least 8 characters",
                    ));
                }
            }
        }
        let base_slug = match &input.slug {
            Some(slug) => {
                let slug = slugify(slug);
                if slug.is_empty() {
                    return Err(AppError::validation("slug must not be empty"));
                }
                slug
            }
            None => slugify(&title),
        };
        let base_slug = if base_slug.is_empty() {
            format!("post-{}", vyasa_common::next_id_i64())
        } else {
            base_slug
        };
        let password_hash = match input.password {
            Some(pwd) if !pwd.is_empty() => Some(crate::user::password::hash_password(&pwd)?),
            _ => None,
        };
        let term_ids = input.term_ids.map(|mut ids| {
            ids.sort_unstable();
            ids.dedup();
            ids
        });
        let (path_prefix, position) = if input.post_type.is_hierarchical() {
            // Take the per-type tree lock before reading placement and locking
            // parent/slug rows inside `insert_with_unique_slug_in`.
            PostsRepo::lock_tree_in(tx, input.post_type).await?;
            Self::placement_in(
                tx,
                input.post_type,
                input.parent_id,
                &base_slug,
                input.position,
            )
            .await?
        } else {
            (None, 0)
        };

        let published_at = (input.status == PostStatus::Published).then(chrono::Utc::now);
        let content = input.content.to_json();
        let mut attempt = 0;
        let row = loop {
            attempt += 1;
            let mut sp = sqlx::Acquire::begin(&mut **tx)
                .await
                .map_err(|err| AppError::db(format!("savepoint begin failed: {err}")))?;
            let result = PostsRepo::insert_with_unique_slug_in(
                &mut sp,
                &NewPost {
                    id: vyasa_common::next_id_i64(),
                    post_type: input.post_type,
                    status: input.status,
                    slug: base_slug.clone(),
                    title: title.clone(),
                    content: content.clone(),
                    excerpt: input.excerpt.clone(),
                    author_id: input.author_id,
                    parent_id: input.parent_id,
                    meta: meta.clone(),
                    published_at,
                    scheduled_for: input.scheduled_for,
                    password_hash: password_hash.clone(),
                    layout: input.layout.clone(),
                    position,
                    path_prefix: path_prefix.clone(),
                },
                term_ids.as_deref(),
            )
            .await;
            match result {
                Ok(row) => {
                    sp.commit()
                        .await
                        .map_err(|err| AppError::db(format!("savepoint commit failed: {err}")))?;
                    break row;
                }
                Err(AppError::Conflict { .. }) if attempt < SLUG_ATTEMPTS => {
                    let _ = sp.rollback().await;
                }
                Err(err) => {
                    let _ = sp.rollback().await;
                    return Err(err);
                }
            }
        };
        let event = if row.status == PostStatus::Published {
            DeferredPostEvent::Published {
                id: row.id,
                author_id: row.author_id,
            }
        } else {
            DeferredPostEvent::Updated {
                id: row.id,
                was_public: false,
                prior_public_path: None,
                listing_changed: false,
            }
        };
        Ok((row, event))
    }

    /// Updates a plugin-managed entry on a caller-owned transaction without
    /// acquiring any extra pool connections.
    ///
    /// Custom field values in `new_fields` are pre-validated by the caller
    /// before opening `tx`. When `allow_direct_restore` is true, a trashed
    /// entry may transition directly to `Draft` or `Published` in one write so
    /// no intermediate `Draft` state is ever committed. Does not clear
    /// `managed_entries.plugin_deleted`; the caller updates `managed_entries`
    /// atomically in the same transaction.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Validation`], [`AppError::Conflict`],
    /// [`AppError::NotFound`] or [`AppError::Db`].
    #[allow(clippy::too_many_lines)]
    pub async fn update_managed_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        id: i64,
        input: UpdatePost,
        new_fields: Option<serde_json::Map<String, serde_json::Value>>,
        allow_direct_restore: bool,
    ) -> Result<(PostRow, DeferredPostEvent), AppError> {
        let current = PostsRepo::get_for_update_in(tx, id).await?;
        if let Some(content) = &input.content {
            content.validate()?;
        }
        if input.meta.as_ref().is_some_and(|m| !m.is_object()) {
            return Err(AppError::validation("meta must be a JSON object"));
        }
        if let Some(status) = input.status {
            let direct_restore = allow_direct_restore
                && current.status == PostStatus::Trash
                && matches!(status, PostStatus::Draft | PostStatus::Published);
            if !direct_restore {
                post_status::ensure_transition(current.status, status)?;
            }
            let has_date = input.scheduled_for.is_some()
                || (!input.clear_schedule && current.scheduled_for.is_some());
            if status == PostStatus::Scheduled && !has_date {
                return Err(AppError::validation("scheduled posts need scheduled_for"));
            }
        }
        let mut slug = None;
        if let Some(requested) = &input.slug {
            let candidate = slugify(requested);
            if candidate.is_empty() {
                return Err(AppError::validation("slug must not be empty"));
            }
            if candidate != current.slug {
                slug = Some(candidate);
            }
        }
        let leaving_trash = current.status == PostStatus::Trash
            && input.status.is_some_and(|s| s != PostStatus::Trash);
        let hier = current.post_type.is_hierarchical();
        if !hier && input.position.is_some() {
            return Err(AppError::validation("this type is not hierarchical"));
        }
        let wanted_slug = slug.as_deref().unwrap_or(&current.slug);
        if !hier
            && (slug.is_some() || leaving_trash)
            && PostsRepo::slug_taken_in(tx, current.post_type, wanted_slug, Some(id)).await?
        {
            return Err(AppError::conflict(if slug.is_some() {
                format!("slug {wanted_slug:?} is already in use")
            } else {
                format!("slug {wanted_slug:?} was taken by another post while this one was trashed")
            }));
        }
        let stored_fields = current.meta.get("fields");
        let fields_changed = new_fields.as_ref().is_some_and(|values| {
            stored_fields.and_then(serde_json::Value::as_object) != Some(values)
                && !(values.is_empty() && stored_fields.is_none())
        });
        let content_changed = input.content.as_ref().is_some_and(|c| {
            serde_json::to_string(&c.to_json()).map_or(true, |s| {
                s != serde_json::to_string(&current.content).unwrap_or_default()
            })
        });
        let touched = content_changed
            || fields_changed
            || input.title.as_ref().is_some_and(|t| *t != current.title)
            || input.excerpt.is_some()
            || slug.is_some()
            || input
                .layout
                .as_ref()
                .is_some_and(|l| current.layout.as_ref() != Some(l));

        let places = leaving_trash
            || slug.is_some()
            || input.parent_id.is_some()
            || input.position.is_some();
        let moves = leaving_trash
            || current.path.is_none()
            || slug.as_deref().is_some_and(|s| s != current.slug)
            || input.parent_id.is_some_and(|p| p != current.parent_id)
            || input.position.is_some_and(|p| p != current.position);
        let tree_changes = if hier && places && moves {
            Some(
                Self::subtree_changes_in(
                    tx,
                    &current,
                    slug.as_deref(),
                    input.parent_id,
                    input.position,
                )
                .await?,
            )
        } else {
            None
        };

        let password_hash = match input.password {
            None => None,
            Some(pwd) if pwd.is_empty() => Some(None),
            Some(pwd) if pwd.len() < 8 => {
                return Err(AppError::validation(
                    "password must be at least 8 characters",
                ));
            }
            Some(pwd) => Some(Some(crate::user::password::hash_password(&pwd)?)),
        };
        let term_ids = input.term_ids.map(|mut ids| {
            ids.sort_unstable();
            ids.dedup();
            ids
        });

        let password_changed = password_hash.is_some();
        let meta_supplied = input.meta.is_some();
        let terms_changed = term_ids.is_some();

        let tree_priors = if let Some(changes) = &tree_changes {
            PostsRepo::apply_tree_in(tx, current.post_type, changes).await?
        } else {
            Vec::new()
        };
        let updated = PostsRepo::update_in(
            tx,
            &PostUpdate {
                id,
                status: input.status,
                slug,
                title: input.title,
                content: input.content.map(|c| c.to_json()),
                excerpt: input.excerpt,
                parent_id: if hier { None } else { input.parent_id },
                position: None,
                meta: input.meta,
                fields: new_fields.map(serde_json::Value::Object),
                scheduled_for: input.scheduled_for,
                clear_schedule: input.clear_schedule,
                password_hash,
                term_ids,
                expect_status: Some(current.status),
                touch_updated_at: touched,
                layout: input.layout,
            },
            false,
        )
        .await?;

        let was_public = current.status == PostStatus::Published;
        let prior_public_path =
            was_public.then(|| current.path.clone().unwrap_or_else(|| current.slug.clone()));
        let status_changed = updated.status != current.status;
        let address_changed = updated.slug != current.slug || updated.path != current.path;
        let fields_changed_after = updated.meta.get("fields") != current.meta.get("fields");
        let meta_changed = meta_supplied && updated.meta != current.meta;
        let listing_changed = status_changed
            || password_changed
            || address_changed
            || touched
            || fields_changed_after
            || meta_changed
            || terms_changed;

        let primary = match input.status {
            Some(PostStatus::Published) if !was_public => DeferredPostEvent::Published {
                id: updated.id,
                author_id: updated.author_id,
            },
            Some(PostStatus::Trash) if current.status != PostStatus::Trash => {
                DeferredPostEvent::Trashed {
                    id: updated.id,
                    was_public,
                    prior_public_path,
                }
            }
            Some(_) if leaving_trash => {
                if touched {
                    DeferredPostEvent::RestoredAndUpdated {
                        id: updated.id,
                        listing_changed,
                    }
                } else {
                    DeferredPostEvent::Restored { id: updated.id }
                }
            }
            _ => DeferredPostEvent::Updated {
                id: updated.id,
                was_public,
                prior_public_path,
                listing_changed,
            },
        };
        let descendants: Vec<(i64, Option<String>)> = tree_priors
            .into_iter()
            .filter(|tp| {
                tp.id != updated.id
                    && tp.status == PostStatus::Published
                    && tp.prior_path.as_deref() != Some(tp.new_path.as_str())
            })
            .map(|tp| (tp.id, Some(tp.prior_path.unwrap_or(tp.slug))))
            .collect();
        let event = if descendants.is_empty() {
            primary
        } else {
            DeferredPostEvent::WithDescendants {
                primary: Box::new(primary),
                descendants,
            }
        };
        Ok((updated, event))
    }

    /// Dedups `ids` and checks that each names a term.
    async fn checked_term_ids(&self, ids: Vec<i64>) -> Result<Vec<i64>, AppError> {
        let mut deduped = ids;
        deduped.sort_unstable();
        deduped.dedup();
        for term_id in &deduped {
            self.terms.get(*term_id).await?;
        }
        Ok(deduped)
    }

    /// The live entries of a hierarchical type as the rules' nodes, read on
    /// an existing transaction.
    async fn hierarchy_nodes_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_type: PostType,
    ) -> Result<Vec<hierarchy::Node>, AppError> {
        Ok(PostsRepo::tree_rows_in(tx, post_type)
            .await?
            .into_iter()
            .map(|r| hierarchy::Node {
                id: r.id,
                parent_id: r.parent_id,
                position: r.position,
                slug: r.slug,
                path: r.path,
            })
            .collect())
    }

    /// Where a new entry of a hierarchical type goes, read on an existing
    /// transaction.
    async fn placement_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        post_type: PostType,
        parent_id: Option<i64>,
        slug: &str,
        position: Option<i32>,
    ) -> Result<(Option<String>, i32), AppError> {
        let prefix = match parent_id {
            None => {
                if hierarchy::RESERVED_ROOT_SLUGS.contains(&slug) {
                    return Err(AppError::validation(format!(
                        "the slug {slug:?} is reserved at the top level of this type"
                    )));
                }
                String::new()
            }
            Some(pid) => {
                let parent = match PostsRepo::get_in(tx, pid).await {
                    Ok(p) => p,
                    Err(AppError::NotFound { .. }) => {
                        return Err(AppError::validation(
                            "parent must be a live entry of the same type",
                        ));
                    }
                    Err(e) => return Err(e),
                };
                if parent.post_type != post_type || parent.status == PostStatus::Trash {
                    return Err(AppError::validation(
                        "parent must be a live entry of the same type",
                    ));
                }
                let limit = i32::try_from(hierarchy::MAX_DEPTH + 1).unwrap_or(i32::MAX);
                let depth = PostsRepo::tree_depth_in(tx, post_type, pid, limit)
                    .await?
                    .and_then(|d| usize::try_from(d).ok())
                    .unwrap_or(1);
                if depth + 1 > hierarchy::MAX_DEPTH {
                    let reach = if depth > hierarchy::MAX_DEPTH {
                        format!(
                            "more than {} levels deep (or its parent chain loops back on itself)",
                            hierarchy::MAX_DEPTH
                        )
                    } else {
                        format!("{} levels deep", depth + 1)
                    };
                    return Err(AppError::validation(format!(
                        "an entry would sit {reach}; the limit is {}",
                        hierarchy::MAX_DEPTH
                    )));
                }
                format!("{}/", parent.path.as_deref().unwrap_or(&parent.slug))
            }
        };
        let position = match position {
            Some(p) => p,
            None => PostsRepo::max_sibling_position_in(tx, post_type, parent_id)
                .await?
                .map_or(10, |max| max.saturating_add(10)),
        };
        Ok((Some(prefix), position))
    }

    /// The live entries of a hierarchical type as the rules' nodes.
    async fn hierarchy_nodes(&self, post_type: PostType) -> Result<Vec<hierarchy::Node>, AppError> {
        Ok(self
            .posts
            .tree_rows(post_type)
            .await?
            .into_iter()
            .map(|r| hierarchy::Node {
                id: r.id,
                parent_id: r.parent_id,
                position: r.position,
                slug: r.slug,
                path: r.path,
            })
            .collect())
    }

    /// Where a new entry of a hierarchical type goes: the path prefix
    /// (the parent's path and `/`, empty at the root) and the position.
    async fn placement(
        &self,
        post_type: PostType,
        parent_id: Option<i64>,
        slug: &str,
        position: Option<i32>,
    ) -> Result<(Option<String>, i32), AppError> {
        // Only the parent's ancestry and its children's top position are
        // read: a create in a 2,600-entry docs tree used to load the whole
        // tree (`hierarchy_nodes`) for these two numbers.
        let prefix = match parent_id {
            None => {
                if hierarchy::RESERVED_ROOT_SLUGS.contains(&slug) {
                    return Err(AppError::validation(format!(
                        "the slug {slug:?} is reserved at the top level of this type"
                    )));
                }
                String::new()
            }
            Some(pid) => {
                let parent = match self.posts.get(pid).await {
                    Ok(p) => p,
                    Err(AppError::NotFound { .. }) => {
                        return Err(AppError::validation(
                            "parent must be a live entry of the same type",
                        ));
                    }
                    Err(e) => return Err(e),
                };
                if parent.post_type != post_type || parent.status == PostStatus::Trash {
                    return Err(AppError::validation(
                        "parent must be a live entry of the same type",
                    ));
                }
                // One level past the limit is enough to refuse (and stops a loop).
                let limit = i32::try_from(hierarchy::MAX_DEPTH + 1).unwrap_or(i32::MAX);
                let depth = self
                    .posts
                    .tree_depth(post_type, pid, limit)
                    .await?
                    .and_then(|d| usize::try_from(d).ok())
                    .unwrap_or(1);
                if depth + 1 > hierarchy::MAX_DEPTH {
                    // The walk stops at `limit`: a chain that long is too
                    // deep or loops back on itself.
                    let reach = if depth > hierarchy::MAX_DEPTH {
                        format!(
                            "more than {} levels deep (or its parent chain loops back on itself)",
                            hierarchy::MAX_DEPTH
                        )
                    } else {
                        format!("{} levels deep", depth + 1)
                    };
                    return Err(AppError::validation(format!(
                        "an entry would sit {reach}; the limit is {}",
                        hierarchy::MAX_DEPTH
                    )));
                }
                format!("{}/", parent.path.as_deref().unwrap_or(&parent.slug))
            }
        };
        let position = match position {
            Some(p) => p,
            None => self
                .posts
                .max_sibling_position(post_type, parent_id)
                .await?
                .map_or(10, |max| max.saturating_add(10)),
        };
        Ok((Some(prefix), position))
    }

    /// Fetches a post by id.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing.
    pub async fn get(&self, id: i64) -> Result<PostRow, AppError> {
        self.posts.get(id).await
    }

    /// Fetches a post by type + slug.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing or trashed.
    pub async fn get_by_slug(&self, post_type: PostType, slug: &str) -> Result<PostRow, AppError> {
        self.posts.get_by_slug(post_type, slug).await
    }

    /// Fetches the live entry of a hierarchical type at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when there is none (a trashed entry
    /// has no address).
    pub async fn get_by_path(&self, post_type: PostType, path: &str) -> Result<PostRow, AppError> {
        self.posts.get_by_path(post_type, path).await
    }

    /// Lists posts by filter, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(&self, filter: &PostFilter) -> Result<Vec<PostRow>, AppError> {
        self.posts.list(filter).await
    }

    /// Lists lightweight projections of public, unprotected entries that can
    /// render listing blocks (`latest-posts`, `collection`), omitting heavy
    /// columns (`content`, `excerpt`, `meta`). Reads one batch of at most
    /// `limit` rows with an id above `after_id`.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn published_listing_candidates(
        &self,
        inherited_types: &[String],
        include_single_entries: bool,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<vyasa_db::content_models::ListingCandidateRow>, AppError> {
        self.posts
            .published_listing_candidates(inherited_types, include_single_entries, after_id, limit)
            .await
    }

    /// Whether `post_id` has at least one `published` descendant in its tree.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn has_published_descendants(&self, post_id: i64) -> Result<bool, AppError> {
        self.posts.has_published_descendants(post_id).await
    }

    /// Counts posts matching a filter.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn count(&self, filter: &PostFilter) -> Result<i64, AppError> {
        self.posts.count(filter).await
    }

    /// Updates a post: validates new content, checks status transition,
    /// re-checks slug uniqueness when the slug changes.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Validation`] on rule violations (with the
    /// offending transition named, or each refused or missing field value
    /// as `fields.<key>: …`), [`AppError::NotFound`] when missing.
    pub async fn update(&self, id: i64, input: UpdatePost) -> Result<PostRow, AppError> {
        self.update_guarded(id, input, None).await
    }

    /// [`PostService::update`] that accepts a proposal with the write.
    ///
    /// # Errors
    ///
    /// As [`PostService::update`], and [`AppError::Conflict`] when the post
    /// moved since the proposal's base or it was already decided.
    pub async fn update_for_proposal(
        &self,
        id: i64,
        input: UpdatePost,
        guard: &ProposalGuard,
    ) -> Result<PostRow, AppError> {
        self.update_guarded(id, input, Some(guard)).await
    }

    /// Checks field values a proposal would set on `current` as the update
    /// that accepts it will.
    ///
    /// # Errors
    ///
    /// [`AppError::Validation`] for values the post cannot take.
    pub async fn check_proposed_fields(
        &self,
        current: &PostRow,
        raw: &serde_json::Value,
    ) -> Result<(), AppError> {
        let values = self.new_field_values(current, raw).await?;
        if publishes(current.status) {
            self.fields
                .check_required(current.post_type, &values)
                .await?;
        }
        Ok(())
    }

    /// The values `fields: raw` would store on `current`: it replaces the
    /// values of the defined fields; what a deleted field left behind stays
    /// until its clean-up.
    async fn new_field_values(
        &self,
        current: &PostRow,
        raw: &serde_json::Value,
    ) -> Result<serde_json::Map<String, serde_json::Value>, AppError> {
        let stored = current.meta.get("fields");
        let checked = self
            .fields
            .validate_values(current.post_type, raw, stored)
            .await?;
        self.fields
            .keep_orphans(current.post_type, checked, stored)
            .await
    }

    #[allow(clippy::too_many_lines)]
    async fn update_guarded(
        &self,
        id: i64,
        input: UpdatePost,
        guard: Option<&ProposalGuard>,
    ) -> Result<PostRow, AppError> {
        if let Some(content) = &input.content {
            content.validate()?;
        }
        if input.meta.as_ref().is_some_and(|m| !m.is_object()) {
            return Err(AppError::validation("meta must be a JSON object"));
        }
        let password_hash = match input.password {
            None => None,
            Some(pwd) if pwd.is_empty() => Some(None), // clear
            Some(pwd) if pwd.len() < 8 => {
                return Err(AppError::validation(
                    "password must be at least 8 characters",
                ));
            }
            Some(pwd) => Some(Some(crate::user::password::hash_password(&pwd)?)),
        };
        let term_ids = match input.term_ids {
            Some(ids) => Some(self.checked_term_ids(ids).await?),
            None => None,
        };
        let content_json = input.content.map(|c| c.to_json());
        let password_changed = password_hash.is_some();
        let meta_supplied = input.meta.is_some();
        let terms_changed = term_ids.is_some();

        for _ in 0..5 {
            let current = self.posts.get(id).await?;
            if let Some(status) = input.status {
                post_status::ensure_transition(current.status, status)?;
                // A cleared schedule does not count as "already has a date".
                let has_date = input.scheduled_for.is_some()
                    || (!input.clear_schedule && current.scheduled_for.is_some());
                if status == PostStatus::Scheduled && !has_date {
                    return Err(AppError::validation("scheduled posts need scheduled_for"));
                }
            }
            let mut slug = None;
            if let Some(requested) = &input.slug {
                let candidate = slugify(requested);
                if candidate.is_empty() {
                    return Err(AppError::validation("slug must not be empty"));
                }
                if candidate != current.slug {
                    slug = Some(candidate);
                }
            }
            let leaving_trash = current.status == PostStatus::Trash
                && input.status.is_some_and(|s| s != PostStatus::Trash);
            let hier = current.post_type.is_hierarchical();
            if !hier && input.position.is_some() {
                return Err(AppError::validation("this type is not hierarchical"));
            }
            // A refused accept must leave a tree's paths alone. The type may
            // have become hierarchical since the proposal was made.
            if guard.is_some() && hier && slug.is_some() {
                return Err(AppError::validation(
                    "a proposal does not change the address of a page in a tree",
                ));
            }
            let wanted_slug = slug.as_deref().unwrap_or(&current.slug);
            if !hier
                && (slug.is_some() || leaving_trash)
                && self
                    .posts
                    .slug_taken(current.post_type, wanted_slug, Some(id))
                    .await?
            {
                return Err(AppError::conflict(if slug.is_some() {
                    format!("slug {wanted_slug:?} is already in use")
                } else {
                    format!(
                        "slug {wanted_slug:?} was taken by another post while this one was trashed"
                    )
                }));
            }
            let stored_fields = current.meta.get("fields");
            let new_fields = match &input.fields {
                Some(raw) => Some(self.new_field_values(&current, raw).await?),
                None => None,
            };
            let resulting = input.status.unwrap_or(current.status);
            let entering = input
                .status
                .is_some_and(|s| s != current.status && publishes(s));
            if publishes(resulting) && (entering || new_fields.is_some()) {
                let effective = match &new_fields {
                    Some(values) => values.clone(),
                    None => stored_fields
                        .and_then(serde_json::Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                };
                self.fields
                    .check_required(current.post_type, &effective)
                    .await?;
            }
            let places = leaving_trash
                || slug.is_some()
                || input.parent_id.is_some()
                || input.position.is_some();
            let moves = leaving_trash
                || current.path.is_none()
                || slug.as_deref().is_some_and(|s| s != current.slug)
                || input.parent_id.is_some_and(|p| p != current.parent_id)
                || input.position.is_some_and(|p| p != current.position);
            let tree_plan = if hier && places && moves {
                Some(
                    self.subtree_changes(
                        &current,
                        slug.as_deref(),
                        input.parent_id,
                        input.position,
                    )
                    .await?,
                )
            } else {
                None
            };

            let post_update = PostUpdate {
                id,
                status: input.status,
                slug,
                title: input.title.clone(),
                content: content_json.clone(),
                excerpt: input.excerpt.clone(),
                parent_id: if hier { None } else { input.parent_id },
                position: None,
                meta: input.meta.clone(),
                fields: new_fields.map(serde_json::Value::Object),
                scheduled_for: input.scheduled_for,
                clear_schedule: input.clear_schedule,
                password_hash: password_hash.clone(),
                term_ids: term_ids.clone(),
                expect_status: Some(current.status),
                touch_updated_at: false,
                layout: input.layout.clone(),
            };
            let outcome = match tree_plan {
                Some((expected, changes)) => {
                    let Some(outcome) = self
                        .posts
                        .update_with_prior_checked(
                            &post_update,
                            current.post_type,
                            &expected,
                            &changes,
                            guard,
                        )
                        .await?
                    else {
                        continue;
                    };
                    outcome
                }
                None => {
                    self.posts
                        .update_with_prior_guarded(&post_update, guard)
                        .await?
                }
            };
            let updated = outcome.row;
            let prior = outcome.prior;

            let was_public = prior.status == PostStatus::Published;
            let prior_public_path =
                was_public.then(|| prior.path.clone().unwrap_or_else(|| prior.slug.clone()));
            let status_changed = updated.status != prior.status;
            let title_changed = updated.title != prior.title;
            let excerpt_changed = updated.excerpt != prior.excerpt;
            let content_changed = updated.content != prior.content;
            let address_changed = updated.slug != prior.slug || updated.path != prior.path;
            let layout_changed = updated.layout != prior.layout;
            let fields_changed = updated.meta.get("fields") != prior.meta.get("fields");
            let meta_changed = meta_supplied && updated.meta != prior.meta;
            let listing_changed = status_changed
                || password_changed
                || address_changed
                || title_changed
                || excerpt_changed
                || content_changed
                || layout_changed
                || fields_changed
                || meta_changed
                || terms_changed
                || outcome.updated_at_touched;
            match input.status {
                Some(PostStatus::Published) if !was_public => {
                    events::emit_published(updated.id, updated.author_id);
                }
                Some(PostStatus::Trash) if prior.status != PostStatus::Trash => {
                    events::emit_trashed(updated.id, was_public, prior_public_path);
                }
                Some(_) if leaving_trash => events::emit_restored(updated.id),
                _ => events::emit_updated_with_listing(
                    updated.id,
                    was_public,
                    prior_public_path,
                    listing_changed,
                ),
            }
            for tp in outcome.tree_priors {
                if tp.id != updated.id
                    && tp.status == PostStatus::Published
                    && tp.prior_path.as_deref() != Some(tp.new_path.as_str())
                {
                    events::emit_updated_with_listing(
                        tp.id,
                        true,
                        Some(tp.prior_path.unwrap_or(tp.slug)),
                        false,
                    );
                }
            }

            return Ok(updated);
        }
        Err(AppError::conflict(
            "the hierarchy changed concurrently while saving; retry",
        ))
    }

    /// Moves a post to trash (slug released for reuse).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing; [`AppError::Db`]
    /// otherwise.
    pub async fn trash(&self, id: i64) -> Result<PostRow, AppError> {
        let row = self
            .update(
                id,
                UpdatePost {
                    meta: None,
                    fields: None,
                    status: Some(PostStatus::Trash),
                    title: None,
                    slug: None,
                    content: None,
                    excerpt: None,
                    scheduled_for: None,
                    clear_schedule: false,
                    password: None,
                    term_ids: None,
                    layout: None,
                    parent_id: None,
                    position: None,
                },
            )
            .await?;
        Ok(row)
    }

    /// Restores a trashed post to draft; conflicts when another post has
    /// claimed the slug in the meantime.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Validation`] when not trashed,
    /// [`AppError::Conflict`] when the slug was taken,
    /// [`AppError::NotFound`] when missing.
    pub async fn restore(&self, id: i64) -> Result<PostRow, AppError> {
        let current = self.posts.get(id).await?;
        if current.status != PostStatus::Trash {
            return Err(AppError::validation(format!(
                "only trashed posts can be restored (status is {})",
                current.status.as_str()
            )));
        }
        // update() re-checks the slug on the way out of the trash and
        // emits the Restored event.
        let row = self
            .update(
                id,
                UpdatePost {
                    meta: None,
                    fields: None,
                    status: Some(PostStatus::Draft),
                    title: None,
                    slug: None,
                    content: None,
                    excerpt: None,
                    scheduled_for: None,
                    clear_schedule: false,
                    password: None,
                    term_ids: None,
                    layout: None,
                    parent_id: None,
                    position: None,
                },
            )
            .await?;
        Ok(row)
    }

    /// Permanently deletes a post.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing.
    pub async fn delete(&self, id: i64) -> Result<(), AppError> {
        // Touch the row first so missing ids 404 instead of no-op.
        self.posts.get(id).await?;
        self.posts.hard_delete(id).await?;
        events::emit_deleted(id);
        Ok(())
    }

    /// Verifies a password for a private post.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Validation`] when the post has no password,
    /// [`AppError::Auth`] when the password is wrong,
    /// [`AppError::NotFound`] when missing.
    pub async fn verify_password(&self, post_id: i64, password: &str) -> Result<(), AppError> {
        let post = self.posts.get(post_id).await?;
        let hash = post
            .password_hash
            .ok_or_else(|| AppError::validation("post is not password protected"))?;
        crate::user::password::verify_password(password, &hash)?;
        Ok(())
    }

    /// Generates a signed read token for a private post after verifying
    /// the password.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Auth`] on wrong password, [`AppError::NotFound`]
    /// when missing.
    pub async fn verify_and_generate_token(
        &self,
        post_id: i64,
        password: &str,
        secret: &[u8],
    ) -> Result<String, AppError> {
        self.verify_password(post_id, password).await?;
        token::generate_token(post_id, secret, token::DEFAULT_TTL_SECS)
    }

    /// Verifies a private-post read token.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Auth`] when invalid.
    pub fn verify_token(&self, post_id: i64, token: &str, secret: &[u8]) -> Result<(), AppError> {
        token::verify_token(token, secret, post_id)
    }

    /// Publishes due scheduled posts (system transition). Called by the
    /// publisher worker and on-demand after scheduling.
    ///
    /// Returns the number of posts published.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn publish_due(&self) -> Result<usize, AppError> {
        // Claim-and-flip in one statement: concurrent publishers split
        // the due rows between them, and a post moved out of `scheduled`
        // after it came due is not published over the author's change.
        let published = self
            .posts
            .publish_scheduled_due(chrono::Utc::now(), 100)
            .await?;
        for post in &published {
            events::emit_published(post.id, post.author_id);
        }
        Ok(published.len())
    }
}

/// Whether an entry in `status` is published or on its way: what
/// required fields are enforced for.
const fn publishes(status: PostStatus) -> bool {
    matches!(status, PostStatus::Published | PostStatus::Scheduled)
}

/// How many times a create re-probes for a free slug after a writer
/// outside the per-base lock took the one it chose.
const SLUG_ATTEMPTS: u32 = 5;

/// What a batch of moves did.
#[derive(Debug, Clone)]
pub struct MoveOutcome {
    /// Entries whose address changed: `(id, old path, new path)`.
    pub changed_paths: Vec<(i64, String, String)>,
    /// Every entry whose parent, position or path changed.
    pub touched: Vec<i64>,
}

impl PostService {
    /// The live entries of a hierarchical type in reading order.
    ///
    /// # Errors
    /// [`AppError::Validation`] for a type that is not hierarchical.
    pub async fn tree(
        &self,
        post_type: PostType,
    ) -> Result<Vec<vyasa_db::repo::posts::TreeRow>, AppError> {
        if !post_type.is_hierarchical() {
            return Err(AppError::validation(format!(
                "{} is not a hierarchical type",
                post_type.as_str()
            )));
        }
        self.posts.tree_rows(post_type).await
    }

    /// Applies `moves` as a whole.
    ///
    /// # Errors
    /// [`AppError::Validation`] naming the rule the final tree breaks;
    /// [`AppError::Conflict`] if a path is taken by an entry outside the tree view.
    pub async fn move_entries(
        &self,
        post_type: PostType,
        moves: &[hierarchy::Move],
    ) -> Result<MoveOutcome, AppError> {
        if !post_type.is_hierarchical() {
            return Err(AppError::validation(format!(
                "{} is not a hierarchical type",
                post_type.as_str()
            )));
        }
        for _ in 0..5 {
            let before = self.hierarchy_nodes(post_type).await?;
            let after = hierarchy::apply_moves(&before, moves).map_err(AppError::validation)?;
            let changed_paths = hierarchy::changed_paths(&before, &after);
            let mut touched: std::collections::BTreeSet<i64> =
                changed_paths.iter().map(|(id, _, _)| *id).collect();
            for node in &after {
                let was = before.iter().find(|b| b.id == node.id);
                if was.is_some_and(|b| b.parent_id != node.parent_id || b.position != node.position)
                {
                    touched.insert(node.id);
                }
            }
            let mut changes = Vec::with_capacity(touched.len());
            for node in after.iter().filter(|n| touched.contains(&n.id)) {
                let path = hierarchy::path_of(&after, node.id)
                    .ok_or_else(|| AppError::internal_msg("a validated tree has no path"))?;
                changes.push(vyasa_db::repo::TreeChange {
                    id: node.id,
                    parent_id: node.parent_id,
                    position: node.position,
                    path,
                });
            }
            let touched: Vec<i64> = touched.into_iter().collect();
            if changes.is_empty() {
                return Ok(MoveOutcome {
                    changed_paths,
                    touched,
                });
            }
            let expected: Vec<TreeSnapshot> = before
                .iter()
                .map(|n| TreeSnapshot {
                    id: n.id,
                    parent_id: n.parent_id,
                    position: n.position,
                    slug: n.slug.clone(),
                    path: n.path.clone(),
                })
                .collect();
            let Some(priors) = self
                .posts
                .apply_tree_checked(post_type, &expected, &changes)
                .await?
            else {
                continue;
            };
            let prior_by_id: std::collections::HashMap<i64, _> =
                priors.into_iter().map(|p| (p.id, p)).collect();
            let first_published = touched
                .iter()
                .find(|id| {
                    prior_by_id
                        .get(id)
                        .is_some_and(|p| p.status == PostStatus::Published)
                })
                .copied();
            if let Some(first_id) = first_published {
                let p = &prior_by_id[&first_id];
                let prior_public_path =
                    Some(p.prior_path.clone().unwrap_or_else(|| p.slug.clone()));
                events::emit_updated_with_listing(first_id, true, prior_public_path, true);
                for id in &touched {
                    if *id == first_id {
                        continue;
                    }
                    let (was_public, prior_public_path) = match prior_by_id.get(id) {
                        Some(p) if p.status == PostStatus::Published => (
                            true,
                            Some(p.prior_path.clone().unwrap_or_else(|| p.slug.clone())),
                        ),
                        _ => (false, None),
                    };
                    events::emit_updated_with_listing(*id, was_public, prior_public_path, false);
                }
            } else {
                for id in &touched {
                    events::emit_updated(*id, false, None);
                }
            }
            return Ok(MoveOutcome {
                changed_paths,
                touched,
            });
        }
        Err(AppError::conflict(
            "the hierarchy changed concurrently while moving entries; retry",
        ))
    }

    /// Recomputes every path of a hierarchical type from its parent links and
    /// slugs, returning how many entries it wrote. For an import, which
    /// inserts entries under throwaway paths and links the parents afterwards.
    ///
    /// # Errors
    /// [`AppError::Validation`] when the links break a rule (a loop, too deep).
    pub async fn rebuild_paths(&self, post_type: PostType) -> Result<usize, AppError> {
        let nodes = self.hierarchy_nodes(post_type).await?;
        hierarchy::validate_tree(&nodes).map_err(AppError::validation)?;
        let mut changes = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let path = hierarchy::path_of(&nodes, node.id)
                .ok_or_else(|| AppError::internal_msg("a validated tree has no path"))?;
            changes.push(vyasa_db::repo::TreeChange {
                id: node.id,
                parent_id: node.parent_id,
                position: node.position,
                path,
            });
        }
        if !changes.is_empty() {
            self.posts.apply_tree(post_type, &changes).await?;
        }
        Ok(changes.len())
    }

    /// The writes that give `current` a new slug, parent or position (or
    /// bring it back from the trash) and its subtree the paths that follow,
    /// read on an existing transaction.
    #[allow(clippy::option_option)]
    async fn subtree_changes_in(
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        current: &PostRow,
        new_slug: Option<&str>,
        new_parent: Option<Option<i64>>,
        new_position: Option<i32>,
    ) -> Result<Vec<vyasa_db::repo::TreeChange>, AppError> {
        let nodes = Self::hierarchy_nodes_in(tx, current.post_type).await?;
        Self::compute_subtree_changes(current, nodes, new_slug, new_parent, new_position)
    }

    /// The writes that give `current` a new slug, parent or position (or
    /// bring it back from the trash) and its subtree the paths that follow,
    /// after checking the resulting tree as a whole.
    #[allow(clippy::option_option)]
    async fn subtree_changes(
        &self,
        current: &PostRow,
        new_slug: Option<&str>,
        new_parent: Option<Option<i64>>,
        new_position: Option<i32>,
    ) -> Result<(Vec<TreeSnapshot>, Vec<vyasa_db::repo::TreeChange>), AppError> {
        let nodes = self.hierarchy_nodes(current.post_type).await?;
        let expected: Vec<TreeSnapshot> = nodes
            .iter()
            .map(|n| TreeSnapshot {
                id: n.id,
                parent_id: n.parent_id,
                position: n.position,
                slug: n.slug.clone(),
                path: n.path.clone(),
            })
            .collect();
        let changes =
            Self::compute_subtree_changes(current, nodes, new_slug, new_parent, new_position)?;
        Ok((expected, changes))
    }

    #[allow(clippy::option_option)]
    fn compute_subtree_changes(
        current: &PostRow,
        mut nodes: Vec<hierarchy::Node>,
        new_slug: Option<&str>,
        new_parent: Option<Option<i64>>,
        new_position: Option<i32>,
    ) -> Result<Vec<vyasa_db::repo::TreeChange>, AppError> {
        let snap = nodes
            .iter()
            .find(|n| n.id == current.id)
            .map(|n| (n.parent_id, n.slug.clone(), n.path.clone()));
        // Not in the tree: coming back from the trash.
        let joining = snap.is_none();
        if joining {
            nodes.push(hierarchy::Node {
                id: current.id,
                parent_id: current.parent_id,
                position: current.position,
                slug: current.slug.clone(),
                path: current.path.clone(),
            });
        }
        for node in &mut nodes {
            if node.id == current.id {
                if let Some(slug) = new_slug {
                    slug.clone_into(&mut node.slug);
                }
                if let Some(parent) = new_parent {
                    node.parent_id = parent;
                }
                if let Some(position) = new_position {
                    node.position = position;
                }
            }
        }
        // An entry placed by this write (a new parent, or back from the trash)
        // must have a live parent; an orphan it leaves where it is (only its
        // content or slug changes) is not refused, so one old orphan does not
        // stop every write to the type.
        let reparented = new_parent.is_some_and(|p| Some(p) != snap.as_ref().map(|s| s.0));
        if joining || reparented {
            hierarchy::check_parent(&nodes, current.id).map_err(AppError::validation)?;
        }
        hierarchy::validate_tree(&nodes).map_err(AppError::validation)?;
        // Parent and slug unchanged (a sync re-puts every entry with its
        // parent and position, or a PUT changes nothing about the tree): no
        // path moves, so the stored one from the same locked snapshot as
        // `expected` is kept and the subtree is not rewritten.
        let slug_changed = new_slug.is_some_and(|s| Some(s) != snap.as_ref().map(|s| s.1.as_str()));
        if !joining && !reparented && !slug_changed {
            if let (Some(path), Some(node)) = (
                snap.and_then(|s| s.2),
                nodes.iter().find(|n| n.id == current.id),
            ) {
                return Ok(vec![vyasa_db::repo::TreeChange {
                    id: current.id,
                    parent_id: node.parent_id,
                    position: node.position,
                    path,
                }]);
            }
        }
        let mut changes = Vec::new();
        for id in hierarchy::subtree_ids(&nodes, current.id) {
            let Some(node) = nodes.iter().find(|n| n.id == id) else {
                continue;
            };
            let path = hierarchy::path_of(&nodes, id)
                .ok_or_else(|| AppError::internal_msg("a validated tree has no path"))?;
            changes.push(vyasa_db::repo::TreeChange {
                id,
                parent_id: node.parent_id,
                position: node.position,
                path,
            });
        }
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::{ensure_transition, transition_allowed, PostStatus};

    #[test]
    fn legal_transitions() {
        assert!(transition_allowed(PostStatus::Draft, PostStatus::Published));
        assert!(transition_allowed(PostStatus::Draft, PostStatus::Scheduled));
        assert!(transition_allowed(PostStatus::Published, PostStatus::Draft));
        assert!(transition_allowed(PostStatus::Trash, PostStatus::Draft));
        assert!(transition_allowed(PostStatus::Draft, PostStatus::Draft));
        // Scheduled -> Published is system-only
        assert!(!transition_allowed(
            PostStatus::Scheduled,
            PostStatus::Published
        ));
    }

    #[test]
    fn illegal_transitions() {
        // Trash must go through draft (restore) before publishing again.
        assert!(!transition_allowed(
            PostStatus::Trash,
            PostStatus::Published
        ));
        assert!(!transition_allowed(
            PostStatus::Trash,
            PostStatus::Scheduled
        ));
        let err = ensure_transition(PostStatus::Trash, PostStatus::Published)
            .err()
            .map_or(String::new(), |e| e.to_string());
        assert!(err.contains("trash -> published"), "err: {err}");
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn subtree_changes_uses_path_from_locked_snapshot_over_stale_current() {
        let db = vyasa_testkit::TestDb::new().await;
        let pool = db.pool().clone();
        let posts = vyasa_db::repo::PostsRepo::new(pool.clone());
        let users = vyasa_db::repo::UsersRepo::new(pool);
        let svc = super::PostService::new(posts);

        let pw = crate::user::password::hash_password("pw-secret-1").unwrap();
        let author = users
            .insert(&vyasa_db::repo::NewUser {
                id: 98_301,
                email: "sub@example.test",
                username: "subauthor",
                display_name: "Sub Author",
                password_hash: Some(&pw),
                role: vyasa_db::models::Role::Author,
                bio: "",
            })
            .await
            .unwrap();
        let ty = vyasa_db::content_models::PostType::register("guide-core-snap").unwrap();
        vyasa_db::content_models::PostType::set_traits("guide-core-snap", true, None).unwrap();
        let parent = svc
            .create(super::CreatePost {
                post_type: ty,
                status: super::PostStatus::Published,
                title: "Guides".into(),
                slug: Some("guides".into()),
                content: crate::block::BlockDocument::new(Vec::new()),
                excerpt: None,
                author_id: author.id,
                parent_id: None,
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: None,
                position: Some(0),
            })
            .await
            .unwrap();
        let child = svc
            .create(super::CreatePost {
                post_type: ty,
                status: super::PostStatus::Published,
                title: "Install".into(),
                slug: Some("install".into()),
                content: crate::block::BlockDocument::new(Vec::new()),
                excerpt: None,
                author_id: author.id,
                parent_id: Some(parent.id),
                scheduled_for: None,
                password: None,
                term_ids: None,
                layout: None,
                position: Some(0),
            })
            .await
            .unwrap();
        // Concurrent parent rename updates child's committed path after `child` was loaded.
        svc.update(
            parent.id,
            super::UpdatePost {
                slug: Some("docs-renamed".into()),
                ..super::UpdatePost::default()
            },
        )
        .await
        .unwrap();

        let (expected, changes) = svc
            .subtree_changes(&child, None, None, Some(4))
            .await
            .unwrap();
        let snap_path = expected
            .iter()
            .find(|n| n.id == child.id)
            .and_then(|n| n.path.as_deref());
        assert_eq!(snap_path, Some("docs-renamed/install"));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "docs-renamed/install");
    }
}
