//! The agent action log, and the snapshot and restore of each kind of item an
//! agent may change. Everything runs on the caller's transaction, so a write
//! and its log row commit together.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;
use vyasa_common::AppError;

/// How long an action can be undone, and how long its `before` is kept.
pub const UNDO_DAYS: i64 = 90;

/// Drops the `before` of every action too old to undo. Returns how many.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn clear_expired_before(pool: &sqlx::PgPool) -> Result<u64, AppError> {
    // A day past the undo window: an app server with a slower clock must not
    // find a swept row still undoable, as a null `before` means a creation.
    let cutoff = Utc::now() - chrono::Duration::days(UNDO_DAYS + 1);
    let done = sqlx::query(
        "UPDATE agent_actions SET before = NULL WHERE before IS NOT NULL AND created_at < $1",
    )
    .bind(cutoff)
    .execute(pool)
    .await
    .map_err(|e| db_err(&e))?;
    Ok(done.rows_affected())
}

/// One logged write.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AgentActionRow {
    /// Snowflake id.
    pub id: i64,
    /// The agent that wrote.
    pub agent_user_id: i64,
    /// Its run.
    pub run_id: i64,
    /// The tool that wrote.
    pub tool: String,
    /// Unique within the run.
    pub call_key: String,
    /// Which kind of item.
    pub item_kind: String,
    /// The item.
    pub item_id: i64,
    /// What an undo writes back; `None` when the action created the item.
    pub before: Option<Value>,
    /// Hash of the item as the action left it.
    pub after_hash: String,
    /// When.
    pub created_at: DateTime<Utc>,
    /// When it was undone.
    pub undone_at: Option<DateTime<Utc>>,
    /// The person who undid it.
    pub undone_by: Option<i64>,
}

fn db_err(e: &sqlx::Error) -> AppError {
    match e.as_database_error() {
        Some(d) if d.is_unique_violation() || d.is_foreign_key_violation() => {
            AppError::conflict("another item took this place since the action")
        }
        _ => AppError::db(format!("agent actions: {e}")),
    }
}

const COLUMNS: &str = "id, agent_user_id, run_id, tool, call_key, item_kind, item_id, before, \
                       after_hash, created_at, undone_at, undone_by";

/// A logged write with the agent's name.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AgentActionListRow {
    /// The logged write.
    #[sqlx(flatten)]
    pub action: AgentActionRow,
    /// The agent's display name.
    pub agent_name: String,
}

const LISTED: &str = "SELECT a.id, a.agent_user_id, a.run_id, a.tool, a.call_key, a.item_kind, \
                      a.item_id, a.before, a.after_hash, a.created_at, a.undone_at, a.undone_by, \
                      u.display_name AS agent_name \
                      FROM agent_actions a JOIN users u ON u.id = a.agent_user_id";

/// One action, without locking it.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn get(pool: &sqlx::PgPool, id: i64) -> Result<Option<AgentActionListRow>, AppError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!("{LISTED} WHERE a.id = $1")))
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| db_err(&e))
}

/// The actions on items of `kinds`, newest first. With `author`, actions on
/// posts and their terms are only those on that user's posts.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn list(
    pool: &sqlx::PgPool,
    kinds: &[&str],
    author: Option<i64>,
    limit: i64,
    offset: i64,
) -> Result<Vec<AgentActionListRow>, AppError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LISTED} WHERE a.item_kind = ANY($1) \
         AND ($2::bigint IS NULL OR a.item_kind NOT IN ('post', 'post_terms') \
         OR EXISTS (SELECT 1 FROM posts p WHERE p.id = a.item_id AND p.author_id = $2)) \
         ORDER BY a.created_at DESC, a.id DESC LIMIT $3 OFFSET $4"
    )))
    .bind(kinds)
    .bind(author)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(|e| db_err(&e))
}

/// Makes writers of one `(run_id, call_key)` take turns until commit.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn lock_call(conn: &mut PgConnection, run_id: i64, key: &str) -> Result<(), AppError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text || ':' || $2, 0))")
        .bind(run_id)
        .bind(key)
        .execute(conn)
        .await
        .map_err(|e| db_err(&e))?;
    Ok(())
}

/// Whether the agent may still write: the site is not paused, it is switched
/// on and not suspended, and a person who is not suspended answers for it. The
/// agent's row stays locked until commit, so switching it off waits for the
/// write, or the write sees the switch.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn may_write(conn: &mut PgConnection, agent_user_id: i64) -> Result<bool, AppError> {
    let on: Option<bool> = sqlx::query_scalar(
        "SELECT a.enabled AND u.suspended_at IS NULL
                AND EXISTS (SELECT 1 FROM users r WHERE r.id = a.responsible_user_id
                      AND r.account_kind = 'person' AND r.suspended_at IS NULL)
                AND NOT COALESCE((SELECT value = 'true'::jsonb FROM options
                      WHERE key = 'agents_global_paused'), false)
           FROM agent_accounts a JOIN users u ON u.id = a.user_id AND u.account_kind = 'agent'
          WHERE a.user_id = $1
            FOR SHARE OF a",
    )
    .bind(agent_user_id)
    .fetch_optional(conn)
    .await
    .map_err(|e| db_err(&e))?;
    Ok(on.unwrap_or(false))
}

/// The row of this call, when it already ran.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn find_call(
    conn: &mut PgConnection,
    run_id: i64,
    key: &str,
) -> Result<Option<AgentActionRow>, AppError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM agent_actions WHERE run_id = $1 AND call_key = $2"
    )))
    .bind(run_id)
    .bind(key)
    .fetch_optional(conn)
    .await
    .map_err(|e| db_err(&e))
}

/// Stores a row; `created_at` and the undo fields of `row` are ignored.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn insert(
    conn: &mut PgConnection,
    row: &AgentActionRow,
) -> Result<AgentActionRow, AppError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO agent_actions (id, agent_user_id, run_id, tool, call_key, item_kind, \
         item_id, before, after_hash) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         RETURNING {COLUMNS}"
    )))
    .bind(row.id)
    .bind(row.agent_user_id)
    .bind(row.run_id)
    .bind(&row.tool)
    .bind(&row.call_key)
    .bind(&row.item_kind)
    .bind(row.item_id)
    .bind(&row.before)
    .bind(&row.after_hash)
    .fetch_one(conn)
    .await
    .map_err(|e| db_err(&e))
}

/// The row, locked until commit.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn lock_row(
    conn: &mut PgConnection,
    id: i64,
) -> Result<Option<AgentActionRow>, AppError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM agent_actions WHERE id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(conn)
    .await
    .map_err(|e| db_err(&e))
}

/// Display name of `user_id` when it is a person who is not suspended.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn person_name(
    conn: &mut PgConnection,
    user_id: i64,
) -> Result<Option<String>, AppError> {
    sqlx::query_scalar(
        "SELECT display_name FROM users \
         WHERE id = $1 AND account_kind = 'person' AND suspended_at IS NULL",
    )
    .bind(user_id)
    .fetch_optional(conn)
    .await
    .map_err(|e| db_err(&e))
}

/// Marks the row undone and writes the audit entry.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn mark_undone(
    conn: &mut PgConnection,
    row: &AgentActionRow,
    person_id: i64,
    person_name: &str,
    ip: &str,
) -> Result<(), AppError> {
    sqlx::query("UPDATE agent_actions SET undone_at = now(), undone_by = $2 WHERE id = $1")
        .bind(row.id)
        .bind(person_id)
        .execute(&mut *conn)
        .await
        .map_err(|e| db_err(&e))?;
    sqlx::query(
        "INSERT INTO audit_log (id, actor_id, actor_name, action, target, detail, ip) \
         VALUES ($1, $2, $3, 'agent.undo', $4, $5, $6)",
    )
    .bind(vyasa_common::next_id_i64())
    .bind(person_id)
    .bind(person_name)
    .bind(format!("{}:{}", row.item_kind, row.item_id))
    .bind(serde_json::json!({
        "action_id": row.id.to_string(),
        "agent_user_id": row.agent_user_id.to_string(),
        "tool": row.tool,
    }))
    .bind(ip)
    .execute(conn)
    .await
    .map_err(|e| db_err(&e))?;
    Ok(())
}

async fn fetch_snapshot(
    conn: &mut PgConnection,
    sql: &'static str,
    id: i64,
) -> Result<Option<Value>, AppError> {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(|e| db_err(&e))
}

async fn write_back(
    conn: &mut PgConnection,
    sql: &'static str,
    id: i64,
    before: &Value,
) -> Result<(), AppError> {
    sqlx::query(sql)
        .bind(id)
        .bind(before)
        .execute(conn)
        .await
        .map_err(|e| db_err(&e))?;
    Ok(())
}

/// The post's editable fields, with the row locked.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn post_snapshot(conn: &mut PgConnection, id: i64) -> Result<Option<Value>, AppError> {
    fetch_snapshot(
        conn,
        "SELECT jsonb_build_object('title', title, 'content', content, 'layout', layout, \
         'excerpt', excerpt, 'slug', slug, 'status', status, 'published_at', published_at, \
         'scheduled_for', scheduled_for, 'meta', meta, 'path', path) FROM posts WHERE id = $1 FOR UPDATE",
        id,
    )
    .await
}

/// Writes a [`post_snapshot`] back and records a revision by `by`. The pages
/// below a hierarchical one follow its path.
///
/// # Errors
/// Returns [`AppError::Conflict`] when the slug is taken, [`AppError::Db`]
/// otherwise.
pub async fn post_restore(
    conn: &mut PgConnection,
    id: i64,
    before: &Value,
    by: i64,
) -> Result<(), AppError> {
    let old_path: Option<String> = sqlx::query_scalar("SELECT path FROM posts WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| db_err(&e))?;
    write_back(
        conn,
        "UPDATE posts SET title = $2->>'title', content = $2->'content', \
         layout = NULLIF($2->'layout', 'null'::jsonb), excerpt = $2->>'excerpt', \
         slug = $2->>'slug', status = $2->>'status', \
         published_at = ($2->>'published_at')::timestamptz, \
         scheduled_for = ($2->>'scheduled_for')::timestamptz, meta = $2->'meta', \
         path = $2->>'path', updated_at = now() WHERE id = $1",
        id,
        before,
    )
    .await?;
    if let (Some(old), Some(new)) = (old_path, before["path"].as_str()) {
        sqlx::query(
            "UPDATE posts SET path = $3 || substr(path, length($2) + 1) \
             WHERE type = (SELECT type FROM posts WHERE id = $1) \
             AND starts_with(path, $2 || '/') AND $2 <> $3",
        )
        .bind(id)
        .bind(old)
        .bind(new)
        .execute(&mut *conn)
        .await
        .map_err(|e| db_err(&e))?;
    }
    // A person's status change ends a plugin's hold on a trashed entry.
    sqlx::query(
        "UPDATE managed_entries SET plugin_deleted = FALSE, updated_at = now() \
         WHERE post_id = $1 AND plugin_deleted",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_err(&e))?;
    post_revision(conn, id, by).await
}

/// Moves a post an agent created to the trash, with a revision by `by`.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn post_trash(conn: &mut PgConnection, id: i64, by: i64) -> Result<(), AppError> {
    post_revision(conn, id, by).await?;
    sqlx::query("UPDATE posts SET status = 'trash', updated_at = now() WHERE id = $1")
        .bind(id)
        .execute(conn)
        .await
        .map_err(|e| db_err(&e))?;
    Ok(())
}

async fn post_revision(conn: &mut PgConnection, id: i64, by: i64) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO post_revisions (id, post_id, title, content, author_id, is_autosave, \
         layout, fields) SELECT $2, id, title, content, $3, false, layout, \
         COALESCE(meta->'fields', '{}'::jsonb) FROM posts WHERE id = $1",
    )
    .bind(id)
    .bind(vyasa_common::next_id_i64())
    .bind(by)
    .execute(conn)
    .await
    .map_err(|e| db_err(&e))?;
    Ok(())
}

/// The sorted term ids of a post, with the post locked. `also` are terms
/// the caller is about to write: they are locked with the current ones, in
/// id order, as a merge locks its two.
///
/// # Errors
/// Returns [`AppError::Conflict`] when a term merge put a term on the post
/// while the locks were waited for, [`AppError::Db`] on database failure.
pub async fn post_terms_snapshot(
    conn: &mut PgConnection,
    post_id: i64,
    also: &[i64],
) -> Result<Option<Value>, AppError> {
    // Lock first, read second: one statement would read the terms as they
    // were before a writer that the lock then waits for.
    // NO KEY: a writer's insert takes a key share on the post.
    let found: Option<i64> =
        sqlx::query_scalar("SELECT id FROM posts WHERE id = $1 FOR NO KEY UPDATE")
            .bind(post_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| db_err(&e))?;
    if found.is_none() {
        return Ok(None);
    }
    // A term being merged or deleted is waited for.
    let locked: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM terms WHERE id = ANY($2) OR id IN \
         (SELECT term_id FROM term_relationships WHERE post_id = $1) \
         ORDER BY id FOR SHARE",
    )
    .bind(post_id)
    .bind(also)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| db_err(&e))?;
    let current: Vec<i64> = sqlx::query_scalar(
        "SELECT term_id FROM term_relationships WHERE post_id = $1 ORDER BY term_id",
    )
    .bind(post_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| db_err(&e))?;
    // A merge finished during the wait can leave a term here that is not
    // locked, and merging that one away would change the set under us.
    if current.iter().any(|term| !locked.contains(term)) {
        return Err(AppError::conflict(
            "the post's terms changed just now, try again",
        ));
    }
    Ok(Some(Value::from(current)))
}

/// The ids of a post's terms, without locks: what a write left. It holds the
/// terms it added by their foreign key and the earlier ones from the snapshot
/// before it, and a term lock here would deadlock with a term delete.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn post_terms_written(conn: &mut PgConnection, post_id: i64) -> Result<Value, AppError> {
    let current: Vec<i64> = sqlx::query_scalar(
        "SELECT term_id FROM term_relationships WHERE post_id = $1 ORDER BY term_id",
    )
    .bind(post_id)
    .fetch_all(conn)
    .await
    .map_err(|e| db_err(&e))?;
    Ok(Value::from(current))
}

/// Writes a [`post_terms_snapshot`] back.
///
/// # Errors
/// Returns [`AppError::Conflict`] when one of the terms is gone,
/// [`AppError::Db`] otherwise.
pub async fn post_terms_restore(
    conn: &mut PgConnection,
    post_id: i64,
    before: &Value,
) -> Result<(), AppError> {
    let ids: Vec<i64> = serde_json::from_value(before.clone())
        .map_err(|e| AppError::db(format!("agent actions: stored term ids: {e}")))?;
    let found: i64 = sqlx::query_scalar("SELECT count(*) FROM terms WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| db_err(&e))?;
    if usize::try_from(found).ok() != Some(ids.len()) {
        return Err(AppError::conflict(
            "one of the earlier terms no longer exists",
        ));
    }
    crate::repo::terms::replace_post_terms(conn, post_id, &ids).await
}

/// Locks the term tree and then terms in id order, as a term update locks a
/// term and its new parent.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn lock_terms_to_reparent(conn: &mut PgConnection, ids: &[i64]) -> Result<(), AppError> {
    crate::repo::terms::lock_hierarchy(conn).await?;
    sqlx::query("SELECT id FROM terms WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(ids)
        .execute(conn)
        .await
        .map_err(|e| db_err(&e))?;
    Ok(())
}

/// A term's fields and how many posts use it, with the term locked.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn term_snapshot(conn: &mut PgConnection, id: i64) -> Result<Option<Value>, AppError> {
    let found: Option<i64> = sqlx::query_scalar("SELECT id FROM terms WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| db_err(&e))?;
    if found.is_none() {
        return Ok(None);
    }
    fetch_snapshot(
        conn,
        "SELECT jsonb_build_object('name', name, 'slug', slug, 'parent_id', parent_id, \
         'meta', meta, 'posts', (SELECT count(*) FROM term_relationships WHERE term_id = $1)) \
         FROM terms WHERE id = $1",
        id,
    )
    .await
}

/// Writes a [`term_snapshot`] back.
///
/// # Errors
/// Returns [`AppError::Conflict`] when the slug or parent no longer fits,
/// [`AppError::Db`] otherwise.
pub async fn term_restore(
    conn: &mut PgConnection,
    id: i64,
    before: &Value,
) -> Result<(), AppError> {
    let cycle: bool = sqlx::query_scalar(
        "WITH RECURSIVE up(id) AS ( \
           SELECT ($2::jsonb->>'parent_id')::bigint \
           UNION SELECT t.parent_id FROM terms t JOIN up ON t.id = up.id) \
         SELECT EXISTS (SELECT 1 FROM up WHERE id = $1)",
    )
    .bind(id)
    .bind(before)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| db_err(&e))?;
    if cycle {
        return Err(AppError::conflict(
            "the earlier parent is now below this term",
        ));
    }
    write_back(
        conn,
        "UPDATE terms SET name = $2->>'name', slug = $2->>'slug', \
         parent_id = ($2->>'parent_id')::bigint, meta = $2->'meta' WHERE id = $1",
        id,
        before,
    )
    .await
}

/// Deletes a term an agent created; `false` while a post uses it or another
/// term is below it.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn term_delete_unused(conn: &mut PgConnection, id: i64) -> Result<bool, AppError> {
    let done = sqlx::query(
        "DELETE FROM terms WHERE id = $1 \
         AND NOT EXISTS (SELECT 1 FROM term_relationships WHERE term_id = $1) \
         AND NOT EXISTS (SELECT 1 FROM terms WHERE parent_id = $1)",
    )
    .bind(id)
    .execute(conn)
    .await
    .map_err(|e| db_err(&e))?;
    Ok(done.rows_affected() == 1)
}

/// A comment's status, with the row locked. Never its text or author.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn comment_snapshot(conn: &mut PgConnection, id: i64) -> Result<Option<Value>, AppError> {
    fetch_snapshot(
        conn,
        "SELECT jsonb_build_object('status', status) FROM comments WHERE id = $1 FOR UPDATE",
        id,
    )
    .await
}

/// Writes a [`comment_snapshot`] back.
///
/// # Errors
/// Returns [`AppError::Db`] on database failure.
pub async fn comment_restore(
    conn: &mut PgConnection,
    id: i64,
    before: &Value,
) -> Result<(), AppError> {
    write_back(
        conn,
        "UPDATE comments SET status = $2->>'status' WHERE id = $1",
        id,
        before,
    )
    .await
}
