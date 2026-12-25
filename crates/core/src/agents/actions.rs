//! The action log and undo. An agent writes content only through
//! [`AgentActions::apply`]: the write and its log row are one transaction.

use std::future::Future;
use std::pin::Pin;

use chrono::{Duration, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use vyasa_common::AppError;
use vyasa_db::repo::agent_actions::{self as store, AgentActionListRow, AgentActionRow};

/// The transaction a write runs in.
pub type Tx = Transaction<'static, Postgres>;

/// What a write returns: the id of the item it changed or created.
pub type Write<'t> = Pin<Box<dyn Future<Output = Result<i64, AppError>> + Send + 't>>;

pub use vyasa_db::repo::agent_actions::UNDO_DAYS;

/// A kind of item an agent may change. A tool can be on an agent's list only
/// if its item kind is one of these.
pub trait Undoable {
    /// Stored in the log.
    const KIND: &'static str;

    /// The fields an undo would write, read with the item locked. `None`: no
    /// such item.
    fn snapshot(
        tx: &mut Tx,
        id: i64,
    ) -> impl Future<Output = Result<Option<Value>, AppError>> + Send;

    /// The fields as a write left them, for the log's hash. Takes no lock the
    /// write does not need.
    fn snapshot_written(
        tx: &mut Tx,
        id: i64,
    ) -> impl Future<Output = Result<Option<Value>, AppError>> + Send {
        Self::snapshot(tx, id)
    }

    /// [`Undoable::snapshot`] ahead of restoring `before`, taking any lock
    /// the restore needs together with the snapshot's own.
    fn snapshot_to_restore(
        tx: &mut Tx,
        id: i64,
        _before: Option<&Value>,
    ) -> impl Future<Output = Result<Option<Value>, AppError>> + Send {
        Self::snapshot(tx, id)
    }

    /// Puts `before` back on behalf of the person `by`; `before` is `None`
    /// when the action created the item. `false`: the item is in use and
    /// stays.
    fn restore(
        tx: &mut Tx,
        id: i64,
        before: Option<&Value>,
        by: i64,
    ) -> impl Future<Output = Result<bool, AppError>> + Send;
}

/// Posts and pages.
#[derive(Debug)]
pub struct Post;

impl Undoable for Post {
    const KIND: &'static str = "post";

    async fn snapshot(tx: &mut Tx, id: i64) -> Result<Option<Value>, AppError> {
        store::post_snapshot(tx, id).await
    }

    async fn restore(
        tx: &mut Tx,
        id: i64,
        before: Option<&Value>,
        by: i64,
    ) -> Result<bool, AppError> {
        match before {
            Some(before) => store::post_restore(tx, id, before, by).await?,
            None => store::post_trash(tx, id, by).await?,
        }
        Ok(true)
    }
}

/// The set of terms of a post; the item is the post.
#[derive(Debug)]
pub struct PostTerms;

impl Undoable for PostTerms {
    const KIND: &'static str = "post_terms";

    async fn snapshot(tx: &mut Tx, id: i64) -> Result<Option<Value>, AppError> {
        store::post_terms_snapshot(tx, id, &[]).await
    }

    async fn snapshot_written(tx: &mut Tx, id: i64) -> Result<Option<Value>, AppError> {
        // Only of an existing post, which the snapshot before the write found.
        store::post_terms_written(tx, id).await.map(Some)
    }

    async fn snapshot_to_restore(
        tx: &mut Tx,
        id: i64,
        before: Option<&Value>,
    ) -> Result<Option<Value>, AppError> {
        // A list that does not parse is refused by the restore.
        let ids: Vec<i64> = before
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        store::post_terms_snapshot(tx, id, &ids).await
    }

    async fn restore(
        tx: &mut Tx,
        id: i64,
        before: Option<&Value>,
        _by: i64,
    ) -> Result<bool, AppError> {
        let none = json!([]);
        store::post_terms_restore(tx, id, before.unwrap_or(&none)).await?;
        Ok(true)
    }
}

/// Categories, tags and custom taxonomy terms.
#[derive(Debug)]
pub struct Term;

impl Undoable for Term {
    const KIND: &'static str = "term";

    async fn snapshot(tx: &mut Tx, id: i64) -> Result<Option<Value>, AppError> {
        store::term_snapshot(tx, id).await
    }

    async fn snapshot_to_restore(
        tx: &mut Tx,
        id: i64,
        before: Option<&Value>,
    ) -> Result<Option<Value>, AppError> {
        // The restore checks the tree for a cycle and takes a key share on
        // the earlier parent.
        if let Some(parent) = before.and_then(|b| b["parent_id"].as_i64()) {
            store::lock_terms_to_reparent(tx, &[id, parent]).await?;
        }
        Self::snapshot(tx, id).await
    }

    async fn restore(
        tx: &mut Tx,
        id: i64,
        before: Option<&Value>,
        _by: i64,
    ) -> Result<bool, AppError> {
        match before {
            Some(before) => store::term_restore(tx, id, before).await.map(|()| true),
            None => store::term_delete_unused(tx, id).await,
        }
    }
}

/// A comment's status.
#[derive(Debug)]
pub struct Comment;

impl Undoable for Comment {
    const KIND: &'static str = "comment";

    async fn snapshot(tx: &mut Tx, id: i64) -> Result<Option<Value>, AppError> {
        store::comment_snapshot(tx, id).await
    }

    async fn restore(
        tx: &mut Tx,
        id: i64,
        before: Option<&Value>,
        _by: i64,
    ) -> Result<bool, AppError> {
        let trash = json!({ "status": "trash" });
        store::comment_restore(tx, id, before.unwrap_or(&trash)).await?;
        Ok(true)
    }
}

/// Who writes, and under which key.
#[derive(Debug, Clone, Copy)]
pub struct Action<'a> {
    /// The agent.
    pub agent_user_id: i64,
    /// Its run.
    pub run_id: i64,
    /// The tool.
    pub tool: &'a str,
    /// The runner's idempotency key: unique per run, so a queue retry writes
    /// nothing twice.
    pub call_key: &'a str,
}

/// The answer to [`AgentActions::undo`].
#[derive(Debug, Clone)]
pub enum Undo {
    /// The item is as it was. Caches and indexes of it are the caller's to
    /// refresh.
    Done(AgentActionRow),
    /// Nothing was written.
    Refused(UndoRefusal),
}

/// Why an action cannot be undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoRefusal {
    /// The one asking is not an active person.
    NotAPerson,
    /// It was undone before.
    AlreadyUndone,
    /// Older than [`UNDO_DAYS`].
    Expired,
    /// The fields an undo would write have changed since.
    Changed,
    /// The item no longer exists.
    Gone,
    /// The item the action created is used now.
    InUse,
    /// No kind of this name can be undone here.
    UnknownKind,
}

/// Agent writes and their undo.
#[derive(Debug, Clone)]
pub struct AgentActions {
    pool: PgPool,
}

impl AgentActions {
    /// Creates the service.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Runs `write` and logs it, in one transaction. `item` is the id the
    /// write changes, `None` when it creates one. A second call with the same
    /// run and key returns the first row and does not run `write`.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Forbidden`] when the agent is switched off, what
    /// `write` returns, [`AppError::NotFound`] when `item` does not exist, and [`AppError::Db`] on database failure. Nothing is
    /// written then.
    pub async fn apply<K, W>(
        &self,
        action: Action<'_>,
        item: Option<i64>,
        write: W,
    ) -> Result<AgentActionRow, AppError>
    where
        K: Undoable,
        W: for<'t> FnOnce(&'t mut Tx) -> Write<'t> + Send,
    {
        let mut tx = self.begin().await?;
        store::lock_call(&mut tx, action.run_id, action.call_key).await?;
        if let Some(row) = store::find_call(&mut tx, action.run_id, action.call_key).await? {
            return Ok(row);
        }
        if !store::may_write(&mut tx, action.agent_user_id).await? {
            return Err(AppError::forbidden("the agent is switched off"));
        }
        let before = match item {
            Some(id) => Some(
                K::snapshot(&mut tx, id)
                    .await?
                    .ok_or_else(|| AppError::not_found(K::KIND, id))?,
            ),
            None => None,
        };
        let id = write(&mut tx).await?;
        if item.is_some_and(|expected| expected != id) {
            return Err(AppError::conflict(
                "the write changed another item than the one logged",
            ));
        }
        let after = K::snapshot_written(&mut tx, id)
            .await?
            .ok_or_else(|| AppError::not_found(K::KIND, id))?;
        let row = store::insert(
            &mut tx,
            &AgentActionRow {
                id: vyasa_common::next_id_i64(),
                agent_user_id: action.agent_user_id,
                run_id: action.run_id,
                tool: action.tool.to_owned(),
                call_key: action.call_key.to_owned(),
                item_kind: K::KIND.to_owned(),
                item_id: id,
                before,
                after_hash: hash(&after),
                created_at: Utc::now(),
                undone_at: None,
                undone_by: None,
            },
        )
        .await?;
        commit(tx).await?;
        Ok(row)
    }

    /// Undoes one action for `person_id`. The caller has checked that they
    /// hold the capability the action itself needs.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] for an unknown action,
    /// [`AppError::Conflict`] when another item took the old slug or a term
    /// is gone, and [`AppError::Db`] on database failure.
    pub async fn undo(&self, action_id: i64, person_id: i64, ip: &str) -> Result<Undo, AppError> {
        let mut tx = self.begin().await?;
        let row = store::lock_row(&mut tx, action_id)
            .await?
            .ok_or_else(|| AppError::not_found("agent action", action_id))?;
        let Some(name) = store::person_name(&mut tx, person_id).await? else {
            return Ok(Undo::Refused(UndoRefusal::NotAPerson));
        };
        if row.undone_at.is_some() {
            return Ok(Undo::Refused(UndoRefusal::AlreadyUndone));
        }
        // Checked by age, not by `before`: that is also null for a creation.
        if Utc::now() - row.created_at >= Duration::days(UNDO_DAYS) {
            return Ok(Undo::Refused(UndoRefusal::Expired));
        }
        let refused = match row.item_kind.as_str() {
            Post::KIND => restore::<Post>(&mut tx, &row, person_id).await?,
            PostTerms::KIND => restore::<PostTerms>(&mut tx, &row, person_id).await?,
            Term::KIND => restore::<Term>(&mut tx, &row, person_id).await?,
            Comment::KIND => restore::<Comment>(&mut tx, &row, person_id).await?,
            _ => Some(UndoRefusal::UnknownKind),
        };
        if let Some(reason) = refused {
            return Ok(Undo::Refused(reason));
        }
        store::mark_undone(&mut tx, &row, person_id, &name, ip).await?;
        commit(tx).await?;
        Ok(Undo::Done(row))
    }

    /// One logged action.
    ///
    /// # Errors
    /// [`AppError::NotFound`] for an unknown id, [`AppError::Db`] on database
    /// failure.
    pub async fn get(&self, id: i64) -> Result<AgentActionListRow, AppError> {
        store::get(&self.pool, id)
            .await?
            .ok_or_else(|| AppError::not_found("agent action", id))
    }

    /// Page `page` (from 1) of the actions on items of `kinds`, newest first.
    ///
    /// # Errors
    /// Returns [`AppError::Db`] on database failure.
    pub async fn list(
        &self,
        kinds: &[&str],
        author: Option<i64>,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<AgentActionListRow>, AppError> {
        let offset = i64::from(page.max(1) - 1) * i64::from(per_page);
        store::list(&self.pool, kinds, author, i64::from(per_page), offset).await
    }

    async fn begin(&self) -> Result<Tx, AppError> {
        self.pool
            .begin()
            .await
            .map_err(|e| AppError::db(format!("agent actions: {e}")))
    }
}

async fn commit(tx: Tx) -> Result<(), AppError> {
    tx.commit()
        .await
        .map_err(|e| AppError::db(format!("agent actions: {e}")))
}

async fn restore<K: Undoable>(
    tx: &mut Tx,
    row: &AgentActionRow,
    by: i64,
) -> Result<Option<UndoRefusal>, AppError> {
    let Some(now) = K::snapshot_to_restore(tx, row.item_id, row.before.as_ref()).await? else {
        return Ok(Some(UndoRefusal::Gone));
    };
    if hash(&now) != row.after_hash {
        return Ok(Some(UndoRefusal::Changed));
    }
    let restored = K::restore(tx, row.item_id, row.before.as_ref(), by).await?;
    Ok((!restored).then_some(UndoRefusal::InUse))
}

/// Hash of the fields an undo writes. A term's post count is not one of them.
fn hash(snapshot: &Value) -> String {
    let mut fields = snapshot.clone();
    if let Some(map) = fields.as_object_mut() {
        map.remove("posts");
    }
    hex::encode(Sha256::digest(fields.to_string().as_bytes()))
}
