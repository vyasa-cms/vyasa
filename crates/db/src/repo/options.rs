//! Options repository (typed JSONB key-value), with a read cache.
//!
//! Option reads are the most frequent query on a public page (site
//! address, title, permalink pattern, per-page count, ...), so inside an
//! HTTP request (see [`request_scope`]) `get` answers from a cache shared
//! by the clones of one repo.
//!
//! The cache is checked against the database, not against a clock: a
//! statement trigger (migration `0056_options_version`) bumps
//! `options_version.version` on every write to `options`, by anyone
//! (another instance, a test, a SQL console). A request's first option
//! read fetches that version together with its value in one statement;
//! when the version moved, the cache is emptied. A request therefore sees
//! every write committed before its first option read, whatever wrote it,
//! and costs the same one query as an uncached read; later reads in it,
//! and reads in later requests until the next write, cost none. A write
//! through this process also empties the cache at once (after its
//! commit), so a read later in the same request sees it.
//!
//! Entries are served only to a request that saw the cache's own version.
//! A request that saw a lower one (its check raced a newer one, or the
//! database was restored to an earlier point under a running instance)
//! reads the database and caches nothing, so a restore is seen at once. A
//! restore that does not fire the trigger (a data-only `pg_restore
//! --disable-triggers`) leaves the counter where it was: restart the
//! instances after one, or write any option.
//!
//! Outside a request scope (jobs, startup, spawned tasks) a read goes to
//! the database, as before the cache.

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;
use sqlx::PgPool;
use vyasa_common::AppError;

use crate::repo::content_proposals::{self, ProposalGuard};

/// The most keys the cache holds; past it, it starts again empty (keys
/// come from code or an options caller, so this is never reached in
/// practice, but a missing key is cached per key).
const MAX_ENTRIES: usize = 1024;

/// Bumped on every option write seen by this process; a cache filled
/// under an older generation is empty.
static GENERATION: AtomicU64 = AtomicU64::new(0);

tokio::task_local! {
    /// The database version this request's first option read saw, once
    /// it has read one.
    static REQUEST: Cell<Option<i64>>;
}

/// Runs `fut` (one HTTP request) with cached option reads; see the module
/// documentation.
pub async fn request_scope<F: Future>(fut: F) -> F::Output {
    REQUEST.scope(Cell::new(None), fut).await
}

/// Drops every cached option read in this process (every repo).
pub fn invalidate_cache() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Cached reads: `None` caches a missing key. Every entry was read at
/// database version `version` or later, under local generation
/// `generation`, and is served only to a request that saw exactly
/// `version`: a request that saw a lower one (a check that raced a newer
/// one, or a database that went back in time) reads the database.
#[derive(Debug, Default)]
struct ReadCache {
    generation: u64,
    version: i64,
    entries: HashMap<String, Option<Value>>,
}

impl ReadCache {
    /// Takes in database version `version`, read under local generation
    /// `current`: a newer version or generation empties the cache. An
    /// older version (a request whose check raced a newer one, or a
    /// database restored to an earlier point) changes nothing here; such a
    /// request misses in [`Self::lookup`] and stores nothing.
    fn validate(&mut self, version: i64, current: u64) {
        if current != self.generation || version > self.version {
            self.entries.clear();
            self.generation = current;
            self.version = self.version.max(version);
        }
    }

    /// The cached read of `key` for a request that saw database version
    /// `seen`, under local generation `current`; the inner `None` is a
    /// cached missing key. Nothing for a request that saw another version
    /// than the cache's.
    #[expect(
        clippy::option_option,
        reason = "outer: cached or not; inner: the key exists or not"
    )]
    fn lookup(&mut self, key: &str, seen: i64, current: u64) -> Option<Option<Value>> {
        if self.generation != current {
            self.entries.clear();
            self.generation = current;
            return None;
        }
        if seen != self.version {
            return None;
        }
        self.entries.get(key).cloned()
    }

    /// Keeps a read made at database version `version` or later, under
    /// local generation `read_at`, only when both are the cache's own (a
    /// value from another version may predate a write, or belong to a
    /// database that has since gone back in time).
    fn store(&mut self, key: &str, value: Option<Value>, version: i64, read_at: u64) {
        if read_at != self.generation || version != self.version {
            return;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.clear();
        }
        self.entries.insert(key.to_owned(), value);
    }
}

/// Data access for the `options` table.
#[derive(Clone, Debug)]
pub struct OptionsRepo {
    pool: PgPool,
    cache: Arc<Mutex<ReadCache>>,
}

impl OptionsRepo {
    /// Creates a repo bound to `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            cache: Arc::default(),
        }
    }

    /// Published posts whose addresses may change with site settings.
    /// # Errors
    /// Returns a database error on failure.
    pub async fn published_posts(&self) -> Result<Vec<crate::content_models::PostRow>, AppError> {
        sqlx::query_as(
            "SELECT *, type AS post_type FROM posts WHERE status = 'published' AND type = 'post'",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(e.to_string()))
    }

    /// Saves a setting and its address redirects atomically.
    /// # Errors
    /// Returns a database error on failure; nothing is committed.
    pub async fn set_with_redirects(
        &self,
        key: &str,
        value: &Value,
        redirects: &[(String, String)],
    ) -> Result<(), AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::db(e.to_string()))?;
        for (from, to) in redirects {
            sqlx::query("DELETE FROM redirects WHERE from_path = $1")
                .bind(to)
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::db(e.to_string()))?;
            sqlx::query("UPDATE redirects SET to_path = $2 WHERE to_path = $1")
                .bind(from)
                .bind(to)
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::db(e.to_string()))?;
            sqlx::query("INSERT INTO redirects (from_path, to_path) VALUES ($1, $2) ON CONFLICT (from_path) DO UPDATE SET to_path = $2").bind(from).bind(to).execute(&mut *tx).await.map_err(|e| AppError::db(e.to_string()))?;
        }
        sqlx::query("INSERT INTO options (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = now()")
            .bind(key).bind(value).execute(&mut *tx).await.map_err(|e| AppError::db(e.to_string()))?;
        let committed = tx.commit().await.map_err(|e| AppError::db(e.to_string()));
        // After the commit, so no read can cache the old value under the
        // new generation; also on a failed commit, whose outcome is unknown.
        invalidate_cache();
        committed
    }

    /// Fetches an option value by key.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing, [`AppError::Db`] on failure.
    pub async fn get(&self, key: &str) -> Result<Value, AppError> {
        let Ok(seen) = REQUEST.try_with(Cell::get) else {
            return self.get_fresh(key).await;
        };
        let read_at = generation();
        if let Some(version) = seen {
            let cached = self.cache().lookup(key, version, read_at);
            let value = if let Some(value) = cached {
                value
            } else {
                let value = self.read(key).await?;
                self.cache().store(key, value.clone(), version, read_at);
                value
            };
            return value.ok_or_else(|| AppError::not_found("option", key));
        }
        // The request's first option read: the value and the version in
        // one statement (one snapshot).
        let (version, value): (i64, Option<Value>) = sqlx::query_as(
            "SELECT (SELECT version FROM options_version), \
                    (SELECT value FROM options WHERE key = $1)",
        )
        .bind(key)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("option get failed: {err}")))?;
        let _ = REQUEST.try_with(|cell| cell.set(Some(version)));
        let mut cache = self.cache();
        cache.validate(version, read_at);
        cache.store(key, value.clone(), version, read_at);
        drop(cache);
        value.ok_or_else(|| AppError::not_found("option", key))
    }

    /// Fetches an option value by key from the database, never from the
    /// cache.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing, [`AppError::Db`] on failure.
    pub async fn get_fresh(&self, key: &str) -> Result<Value, AppError> {
        self.read(key)
            .await?
            .ok_or_else(|| AppError::not_found("option", key))
    }

    async fn read(&self, key: &str) -> Result<Option<Value>, AppError> {
        sqlx::query_scalar::<_, Value>("SELECT value FROM options WHERE key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("option get failed: {err}")))
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, ReadCache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fetches an option or returns `default` when missing.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn get_or_default(&self, key: &str, default: Value) -> Result<Value, AppError> {
        match self.get(key).await {
            Ok(value) => Ok(value),
            Err(AppError::NotFound { .. }) => Ok(default),
            Err(err) => Err(err),
        }
    }

    /// Sets an option (upsert).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set(&self, key: &str, value: &Value) -> Result<(), AppError> {
        let written = sqlx::query(
            "INSERT INTO options (key, value) VALUES ($1, $2)
             ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = now()",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("option set failed: {err}")));
        // After the write (see `set_with_redirects`), whatever its result.
        invalidate_cache();
        written.map(|_| ())
    }

    /// The stored value of `key`, past the read cache: what a proposal's
    /// base is taken from.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn stored(&self, key: &str) -> Result<Option<Value>, AppError> {
        sqlx::query_scalar("SELECT value FROM options WHERE key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("option read failed: {err}")))
    }

    /// Writes `value` and accepts the proposal of `guard`, in one
    /// transaction, only while the stored value matches its base.
    ///
    /// # Errors
    ///
    /// [`AppError::Conflict`] when the option moved or the proposal was
    /// already decided; [`AppError::Db`] on database failure.
    pub async fn set_for_proposal(
        &self,
        key: &str,
        value: &Value,
        guard: &ProposalGuard,
    ) -> Result<(), AppError> {
        let db = |err: sqlx::Error| AppError::db(format!("option set failed: {err}"));
        let mut tx = self.pool.begin().await.map_err(db)?;
        content_proposals::claim(&mut tx, guard).await?;
        let current: Option<Value> =
            sqlx::query_scalar("SELECT value FROM options WHERE key = $1 FOR UPDATE")
                .bind(key)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if content_proposals::option_base(current.as_ref()) != guard.base {
            return Err(content_proposals::moved_base());
        }
        // A key that was absent has no row to lock: DO NOTHING loses to a
        // writer that stored it first.
        let sql = if current.is_some() {
            "UPDATE options SET value = $2, updated_at = now() WHERE key = $1"
        } else {
            "INSERT INTO options (key, value) VALUES ($1, $2) ON CONFLICT (key) DO NOTHING"
        };
        let written = sqlx::query(sql)
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if written.rows_affected() == 0 {
            return Err(content_proposals::moved_base());
        }
        let committed = tx.commit().await.map_err(db);
        invalidate_cache();
        committed
    }

    /// The capability names of the custom role `slug`, or `None` when
    /// there is no such role: what validating an option that names a role
    /// needs to know.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn custom_role_capabilities(
        &self,
        slug: &str,
    ) -> Result<Option<Vec<String>>, AppError> {
        sqlx::query_scalar("SELECT capabilities FROM roles WHERE slug = $1")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("role lookup failed: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_is_served_until_the_database_version_moves() {
        let mut cache = ReadCache::default();
        cache.validate(5, 0);
        assert_eq!(cache.lookup("k", 5, 0), None);
        cache.store("k", Some(Value::from(1)), 5, 0);
        cache.store("gone", None, 5, 0);
        assert_eq!(cache.lookup("k", 5, 0), Some(Some(Value::from(1))));
        assert_eq!(
            cache.lookup("gone", 5, 0),
            Some(None),
            "a missing key is cached too"
        );
        // The same version in a later request: still served.
        cache.validate(5, 0);
        assert_eq!(cache.lookup("k", 5, 0), Some(Some(Value::from(1))));
        // A write anywhere moved it: empty.
        cache.validate(6, 0);
        assert_eq!(cache.lookup("k", 6, 0), None);
        assert_eq!(cache.lookup("gone", 6, 0), None);
    }

    #[test]
    fn a_request_that_saw_an_older_version_neither_empties_nor_fills_the_cache() {
        let mut cache = ReadCache::default();
        cache.validate(7, 0);
        cache.store("k", Some(Value::from("new")), 7, 0);
        // A request whose check returned 6 after another request's 7: it
        // reads the database, and the cache keeps serving requests at 7.
        cache.validate(6, 0);
        assert_eq!(cache.lookup("k", 6, 0), None);
        assert_eq!(cache.lookup("k", 7, 0), Some(Some(Value::from("new"))));
        cache.store("j", Some(Value::from("old")), 6, 0);
        assert_eq!(cache.lookup("j", 7, 0), None, "read at 6, kept only at 7");
    }

    /// Review 08cda571d, 1: the database went back in time (a restore to
    /// an earlier point) under a running instance. Requests that see the
    /// lower version read the database, never the newer cached values.
    #[test]
    fn a_database_restored_to_an_older_version_is_read_not_the_cache() {
        let mut cache = ReadCache::default();
        cache.validate(100, 0);
        cache.store("site_url", Some(Value::from("B")), 100, 0);
        for _ in 0..3 {
            cache.validate(90, 0);
            assert_eq!(cache.lookup("site_url", 90, 0), None);
            cache.store("site_url", Some(Value::from("A")), 90, 0);
        }
        // Once the counter climbs past the old value, caching resumes.
        cache.validate(101, 0);
        assert_eq!(cache.lookup("site_url", 101, 0), None);
        cache.store("site_url", Some(Value::from("A")), 101, 0);
        assert_eq!(
            cache.lookup("site_url", 101, 0),
            Some(Some(Value::from("A")))
        );
    }

    #[test]
    fn a_local_write_empties_the_cache_and_drops_reads_from_before_it() {
        let mut cache = ReadCache::default();
        cache.validate(1, 3);
        cache.store("k", Some(Value::from(1)), 1, 3);
        assert_eq!(cache.lookup("k", 1, 4), None);
        // A read started under generation 3 finishes after the write.
        cache.store("k", Some(Value::from("old")), 1, 3);
        assert_eq!(cache.lookup("k", 1, 4), None);
        cache.store("k", Some(Value::from(2)), 1, 4);
        assert_eq!(cache.lookup("k", 1, 4), Some(Some(Value::from(2))));
    }

    #[test]
    fn the_cache_is_bounded() {
        let mut cache = ReadCache::default();
        for i in 0..=MAX_ENTRIES {
            cache.store(&format!("k{i}"), None, 0, 0);
        }
        assert!(cache.entries.len() <= MAX_ENTRIES);
    }

    #[test]
    fn invalidating_moves_the_generation() {
        let before = generation();
        invalidate_cache();
        assert!(generation() > before);
    }
}
