//! What imported entries were converted from, kept until their cleanup is
//! finished.

use chrono::{DateTime, Utc};
use sqlx::types::Json;
use sqlx::PgPool;
use vyasa_common::AppError;

/// A row of `imported_sources`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ImportedSourceRow {
    /// The imported entry.
    pub post_id: i64,
    /// The HTML as the source held it.
    pub html: String,
    /// What the converter could not place.
    pub warnings: Json<Vec<String>>,
    /// When it was imported.
    pub imported_at: DateTime<Utc>,
}

/// Store for [`ImportedSourceRow`].
#[derive(Clone, Debug)]
pub struct ImportedSourcesRepo {
    pool: PgPool,
}

impl ImportedSourcesRepo {
    /// A store on `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Keeps the source of an entry that was just imported.
    ///
    /// # Errors
    /// [`AppError::Db`], also when the entry already has one.
    pub async fn insert(
        &self,
        post_id: i64,
        html: &str,
        warnings: &[String],
    ) -> Result<(), AppError> {
        sqlx::query("INSERT INTO imported_sources (post_id, html, warnings) VALUES ($1, $2, $3)")
            .bind(post_id)
            .bind(html)
            .bind(Json(warnings))
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::db(e.to_string()))?;
        Ok(())
    }

    /// The source kept for an entry, if any.
    ///
    /// # Errors
    /// [`AppError::Db`].
    pub async fn get(&self, post_id: i64) -> Result<Option<ImportedSourceRow>, AppError> {
        sqlx::query_as(
            "SELECT post_id, html, warnings, imported_at FROM imported_sources WHERE post_id = $1",
        )
        .bind(post_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(e.to_string()))
    }

    /// Removes an entry's source; `false` when there was none.
    ///
    /// # Errors
    /// [`AppError::Db`].
    pub async fn delete(&self, post_id: i64) -> Result<bool, AppError> {
        let done = sqlx::query("DELETE FROM imported_sources WHERE post_id = $1")
            .bind(post_id)
            .execute(&self.pool)
            .await
            .map_err(|e| AppError::db(e.to_string()))?;
        Ok(done.rows_affected() == 1)
    }

    /// Records the old addresses of an imported entry. An address already
    /// recorded keeps the entry it has.
    ///
    /// # Errors
    /// [`AppError::Db`].
    pub async fn add_addresses(&self, post_id: i64, addresses: &[String]) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO imported_addresses (address, post_id)
             SELECT a, $1 FROM unnest($2::text[]) AS a ON CONFLICT DO NOTHING",
        )
        .bind(post_id)
        .bind(addresses)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::db(e.to_string()))?;
        Ok(())
    }

    /// The old addresses recorded for an entry.
    ///
    /// # Errors
    /// [`AppError::Db`].
    pub async fn addresses_of(&self, post_id: i64) -> Result<Vec<String>, AppError> {
        sqlx::query_scalar(
            "SELECT address FROM imported_addresses WHERE post_id = $1 ORDER BY address",
        )
        .bind(post_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(e.to_string()))
    }

    /// Which of `addresses` belong to an imported entry, and to which.
    ///
    /// # Errors
    /// [`AppError::Db`].
    pub async fn posts_at(&self, addresses: &[String]) -> Result<Vec<(String, i64)>, AppError> {
        sqlx::query_as("SELECT address, post_id FROM imported_addresses WHERE address = ANY($1)")
            .bind(addresses)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::db(e.to_string()))
    }
}
