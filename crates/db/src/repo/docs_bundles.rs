//! Docs bundles and the channels that serve them (migration `0059_docs_bundles`).
//!
//! A bundle is one prebuilt `vyasa-docs-bundle/2` archive, named by its
//! `bundle_id`. A channel is one served version of a product
//! (`/docs/<product>/<slug>/`) and points at the bundle it serves. Every
//! write to `docs_channels` bumps `docs_channels_version` (a statement
//! trigger), which instances compare once per request to reload their
//! channel map.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use vyasa_common::AppError;

/// One bundle the site holds.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DocsBundleRow {
    /// The sha256 of the bundle's manifest (with its id field empty), hex.
    pub bundle_id: String,
    /// The product the bundle documents (`engine`).
    pub product: String,
    /// The docs version it holds (`0.3`, `next`).
    pub version: String,
    /// The source commit it was built from.
    pub source_commit: String,
    /// Pages in the bundle.
    pub page_count: i64,
    /// Unpacked size in bytes.
    pub bytes: i64,
    /// Lifecycle state: `uploaded`, `verified`, `refused`, `checked`, `failed`, `active`.
    pub state: String,
    /// When the site took it in.
    pub imported_at: DateTime<Utc>,
    /// When it passed (or failed) the check.
    pub checked_at: Option<DateTime<Utc>>,
}

/// A bundle to record.
#[derive(Debug, Clone)]
pub struct NewDocsBundle<'a> {
    /// The bundle id (lowercase hex sha256).
    pub bundle_id: &'a str,
    /// Product.
    pub product: &'a str,
    /// Docs version.
    pub version: &'a str,
    /// Source commit.
    pub source_commit: &'a str,
    /// Page count.
    pub page_count: i64,
    /// Unpacked bytes.
    pub bytes: i64,
    /// Initial state.
    pub state: &'a str,
}

/// One served version of a product.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DocsChannelRow {
    /// Product.
    pub product: String,
    /// Address segment under `/docs/<product>/`.
    pub slug: String,
    /// The switcher's label (`0.3`, `next`).
    pub label: String,
    /// Order in the switcher (ascending).
    pub position: i32,
    /// The channel `/docs/<product>` redirects to.
    pub latest: bool,
    /// The bundle it serves; none means the channel is inactive.
    pub active_bundle: Option<String>,
    /// The last-good bundle a rollback returns to.
    pub previous_bundle: Option<String>,
    /// A frozen channel serves its bundle and takes no new activation.
    pub frozen: bool,
}

/// What an activation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activation {
    /// The channel now serves the bundle.
    Activated {
        /// The channels' counter (`docs_channels_version`) as this switch
        /// committed it: the post-activation probe judges and switches back
        /// only while the counter is still this value.
        version: i64,
    },
    /// The channel already served it; nothing changed.
    Unchanged,
    /// The channel already served it; these of its settings changed.
    Updated {
        /// Its switcher label.
        label: bool,
        /// Its switcher position.
        position: bool,
        /// It became the product's latest.
        latest: bool,
    },
}

/// Which bundle states [`DocsBundlesRepo::activate`] accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationGate {
    /// Only a bundle that passed the check (`checked`), or one a channel
    /// already served (`active`, the roll-forward after a rollback). The
    /// API's activate route uses this (design section 5).
    Checked,
    /// Any state but `refused`, `failed` and `uploaded`: the operator's
    /// `vyasa docs activate`, which serves a bundle it has just unpacked and
    /// checked against the sanitizer on this node, without the HTTP check.
    /// An `uploaded` bundle never passed the sanitizer as far as the site
    /// knows: [`DocsBundlesRepo::activate`] refuses it, and
    /// [`DocsBundlesRepo::record_and_activate`] moves it to `verified` in its
    /// transaction (its caller checked the HTML).
    Force,
}

const BUNDLE_COLUMNS: &str =
    "bundle_id, product, version, source_commit, page_count, bytes, state, imported_at, checked_at";
const CHANNEL_COLUMNS: &str =
    "product, slug, label, position, latest, active_bundle, previous_bundle, frozen";

/// Data access for `docs_bundles`, `docs_channels` and their version counter.
#[derive(Clone, Debug)]
pub struct DocsBundlesRepo {
    pool: PgPool,
}

impl DocsBundlesRepo {
    /// Creates a repo bound to `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The channel counter: it moves on every write to `docs_channels`.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn channels_version(&self) -> Result<i64, AppError> {
        sqlx::query_scalar("SELECT version FROM docs_channels_version")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::db(format!("docs channel version read failed: {e}")))
    }

    /// Every channel with the counter it was read at, in one statement, so
    /// a map built from them is never newer or older than its version.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn channels_at_version(&self) -> Result<(i64, Vec<DocsChannelRow>), AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::db(format!("docs channel read failed: {e}")))?;
        // One snapshot for both reads.
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::db(format!("docs channel read failed: {e}")))?;
        let version: i64 = sqlx::query_scalar("SELECT version FROM docs_channels_version")
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| AppError::db(format!("docs channel read failed: {e}")))?;
        let rows: Vec<DocsChannelRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {CHANNEL_COLUMNS} FROM docs_channels ORDER BY product, position, slug"
        )))
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::db(format!("docs channel read failed: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| AppError::db(format!("docs channel read failed: {e}")))?;
        Ok((version, rows))
    }

    /// Records a bundle; a bundle already recorded is left as it is.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure (including a value the table's checks refuse).
    pub async fn insert_bundle(&self, b: &NewDocsBundle<'_>) -> Result<(), AppError> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| AppError::db(format!("docs bundle insert failed: {e}")))?;
        insert_bundle_in(&mut conn, b).await
    }

    /// Takes the import lock of `bundle_id`: a transaction holding a Postgres advisory lock on the id, so two
    /// processes (two API nodes, an API node and the CLI) never both find the bundle missing and both write its
    /// archive. The lock goes with the transaction: at [`ImportLock::insert`], or when the lock is dropped.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn lock_import(&self, bundle_id: &str) -> Result<ImportLock, AppError> {
        let map = |e: sqlx::Error| AppError::db(format!("docs bundle import lock failed: {e}"));
        let mut tx = self.pool.begin().await.map_err(map)?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('docs_bundle_import:' || $1, 0))",
        )
        .bind(bundle_id)
        .execute(&mut *tx)
        .await
        .map_err(map)?;
        Ok(ImportLock { tx })
    }

    /// One bundle by id.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn bundle(&self, bundle_id: &str) -> Result<Option<DocsBundleRow>, AppError> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {BUNDLE_COLUMNS} FROM docs_bundles WHERE bundle_id = $1"
        )))
        .bind(bundle_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::db(format!("docs bundle lookup failed: {e}")))
    }

    /// Moves a bundle from state `from` to state `to` when it is in `from`
    /// (compare-and-set), so two verify or check jobs never both decide. A
    /// move to `checked` or `failed` records the check time.
    /// False when the bundle is unknown or in another state.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure (including a state the table refuses).
    pub async fn set_state(&self, bundle_id: &str, from: &str, to: &str) -> Result<bool, AppError> {
        let done =
            sqlx::query(
                "UPDATE docs_bundles
                     SET state = $3,
                         checked_at = CASE WHEN $3 IN ('checked', 'failed') THEN now() ELSE checked_at END
                 WHERE bundle_id = $1 AND state = $2",
            )
                .bind(bundle_id)
                .bind(from)
                .bind(to)
                .execute(&self.pool)
                .await
                .map_err(|e| AppError::db(format!("docs bundle state change failed: {e}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Creates a channel, or updates its label, position and latest mark.
    /// Marking it latest clears the mark on the product's other channels in
    /// the same transaction.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure (including a slug the table refuses).
    pub async fn upsert_channel(
        &self,
        product: &str,
        slug: &str,
        label: &str,
        position: i32,
        latest: bool,
    ) -> Result<(), AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::db(format!("docs channel write failed: {e}")))?;
        upsert_channel_in(&mut tx, product, slug, label, position, latest).await?;
        tx.commit()
            .await
            .map_err(|e| AppError::db(format!("docs channel write failed: {e}")))
    }

    /// Freezes or unfreezes a channel. False when there is no such channel.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn set_frozen(
        &self,
        product: &str,
        slug: &str,
        frozen: bool,
    ) -> Result<bool, AppError> {
        let done =
            sqlx::query("UPDATE docs_channels SET frozen = $3 WHERE product = $1 AND slug = $2")
                .bind(product)
                .bind(slug)
                .bind(frozen)
                .execute(&self.pool)
                .await
                .map_err(|e| AppError::db(format!("docs channel write failed: {e}")))?;
        Ok(done.rows_affected() == 1)
    }

    /// Points a channel at `bundle_id` in one transaction: the bundle it
    /// served becomes its `previous_bundle` (last-good), and the bundle's
    /// state becomes `active`.
    ///
    /// # Errors
    /// [`AppError::NotFound`] for an unknown channel or bundle;
    /// [`AppError::Validation`] when the bundle is for another product or
    /// in a state `gate` does not accept (`refused` and `failed` never;
    /// `uploaded` and `verified` only with [`ActivationGate::Force`]);
    /// [`AppError::Conflict`] when the channel is frozen;
    /// [`AppError::Db`] on failure.
    pub async fn activate(
        &self,
        product: &str,
        slug: &str,
        bundle_id: &str,
        gate: ActivationGate,
    ) -> Result<Activation, AppError> {
        let mut tx = self.pool.begin().await.map_err(activation_error)?;
        let done = activate_in(&mut tx, product, slug, bundle_id, gate).await?;
        tx.commit().await.map_err(activation_error)?;
        Ok(done)
    }

    /// Records `bundle`, creates or updates its channel and activates the
    /// bundle on it, all in one transaction: when any step fails nothing is
    /// written (no new channel, no moved latest mark, no counter bump).
    ///
    /// A frozen channel that does not already serve the bundle is refused
    /// under its row lock, before its label or latest mark changes. Under
    /// [`ActivationGate::Force`] an `uploaded` bundle is moved to `verified`
    /// in the same transaction (the caller has checked its HTML).
    ///
    /// # Errors
    /// The errors of [`Self::activate`], and [`AppError::Db`] for a value
    /// the tables refuse.
    pub async fn record_and_activate(
        &self,
        bundle: &NewDocsBundle<'_>,
        slug: &str,
        settings: &ChannelSettings<'_>,
        gate: ActivationGate,
    ) -> Result<Activation, AppError> {
        let product = bundle.product;
        let mut tx = self.pool.begin().await.map_err(activation_error)?;
        insert_bundle_in(&mut tx, bundle).await?;
        if gate == ActivationGate::Force {
            // The caller checked this bundle's HTML against the sanitizer, which is what `verified` means. Promoted
            // here so a refused switch (a frozen channel, a database error) leaves it `uploaded`.
            sqlx::query(
                "UPDATE docs_bundles SET state = 'verified'
                 WHERE bundle_id = $1 AND state = 'uploaded'",
            )
            .bind(bundle.bundle_id)
            .execute(&mut *tx)
            .await
            .map_err(activation_error)?;
        }
        let existing: Option<DocsChannelRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {CHANNEL_COLUMNS} FROM docs_channels
             WHERE product = $1 AND slug = $2 FOR UPDATE"
        )))
        .bind(product)
        .bind(slug)
        .fetch_optional(&mut *tx)
        .await
        .map_err(activation_error)?;
        if let Some(c) = &existing {
            if c.frozen && c.active_bundle.as_deref() != Some(bundle.bundle_id) {
                return Err(AppError::conflict(format!(
                    "docs channel {product}/{slug} is frozen"
                )));
            }
        }
        let asked = settings.label.is_some() || settings.position.is_some() || settings.latest;
        let upsert = match &existing {
            None => Some((
                settings.label.unwrap_or(settings.new_label),
                settings.position.unwrap_or(0),
                settings.latest,
            )),
            Some(c) if asked => Some((
                settings.label.unwrap_or(&c.label),
                settings.position.unwrap_or(c.position),
                settings.latest || c.latest,
            )),
            Some(_) => None,
        };
        if let Some((label, position, latest)) = upsert {
            upsert_channel_in(&mut tx, product, slug, label, position, latest).await?;
        }
        let done = activate_in(&mut tx, product, slug, bundle.bundle_id, gate).await?;
        tx.commit().await.map_err(activation_error)?;
        // Already served: say which settings changed, if any.
        if let (Activation::Unchanged, Some(c), Some((label, position, latest))) =
            (done, &existing, upsert)
        {
            let (label, position, latest) =
                (label != c.label, position != c.position, latest != c.latest);
            if label || position || latest {
                return Ok(Activation::Updated {
                    label,
                    position,
                    latest,
                });
            }
        }
        Ok(done)
    }

    /// Switches a channel back to its `previous_bundle`, swapping the two, and
    /// returns the bundle it serves now; `None` when the channel has no
    /// previous bundle (nothing changes).
    ///
    /// # Errors
    /// [`AppError::NotFound`] for an unknown channel; [`AppError::Conflict`]
    /// when the channel is frozen (it serves its bundle and nothing else);
    /// [`AppError::Db`] on failure.
    pub async fn rollback(&self, product: &str, slug: &str) -> Result<Option<String>, AppError> {
        Ok(self
            .rollback_from(product, slug, None, None)
            .await?
            .map(|(now, _)| now))
    }

    /// [`Self::rollback`], only while the channel still serves `from` and
    /// would go back to `to` when they are given: the post-activation probe's
    /// switch back must not undo an activation that came after the one it
    /// probed, and a caller that unpacked `to` must not switch to another
    /// bundle. Returns the bundles the channel serves and keeps as previous
    /// after the swap, as committed (no read after the commit).
    ///
    /// # Errors
    /// As [`Self::rollback`], and [`AppError::Conflict`] when the channel
    /// serves another bundle than `from`, or would go back to another bundle
    /// than `to` (nothing changes).
    pub async fn rollback_from(
        &self,
        product: &str,
        slug: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Option<(String, Option<String>)>, AppError> {
        self.swap_back(product, slug, from, to, None).await
    }

    /// [`Self::rollback_from`], and only while the channels' counter
    /// (`docs_channels_version`) is still `version`: the post-activation
    /// probe passes the counter it read when it began, so any switch since
    /// then, of any channel and even two that restore the same pair, makes
    /// the switch back a conflict. The counter row is locked in the same
    /// transaction, so no channel write can land between the check and the
    /// swap.
    ///
    /// # Errors
    /// As [`Self::rollback_from`], and [`AppError::Conflict`] when the
    /// counter moved (nothing changes).
    pub async fn rollback_at(
        &self,
        product: &str,
        slug: &str,
        from: Option<&str>,
        to: Option<&str>,
        version: i64,
    ) -> Result<Option<(String, Option<String>)>, AppError> {
        self.swap_back(product, slug, from, to, Some(version)).await
    }

    async fn swap_back(
        &self,
        product: &str,
        slug: &str,
        from: Option<&str>,
        to: Option<&str>,
        version: Option<i64>,
    ) -> Result<Option<(String, Option<String>)>, AppError> {
        let map = |e: sqlx::Error| AppError::db(format!("docs rollback failed: {e}"));
        let mut tx = self.pool.begin().await.map_err(map)?;
        let row: Option<(Option<String>, Option<String>, bool)> = sqlx::query_as(
            "SELECT active_bundle, previous_bundle, frozen FROM docs_channels
             WHERE product = $1 AND slug = $2 FOR UPDATE",
        )
        .bind(product)
        .bind(slug)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map)?;
        let Some((active, previous, frozen)) = row else {
            return Err(AppError::not_found(
                "docs channel",
                format!("{product}/{slug}"),
            ));
        };
        if frozen {
            return Err(AppError::conflict(format!(
                "docs channel {product}/{slug} is frozen"
            )));
        }
        if let Some(expected) = version {
            // Locked after the channel row, the order every channel write takes (its trigger bumps this row).
            let now: i64 =
                sqlx::query_scalar("SELECT version FROM docs_channels_version FOR UPDATE")
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(map)?;
            if now != expected {
                return Err(AppError::conflict(format!(
                    "docs channels changed since the probe of {product}/{slug} began"
                )));
            }
        }
        if let Some(from) = from {
            if active.as_deref() != Some(from) {
                return Err(AppError::conflict(format!(
                    "docs channel {product}/{slug} no longer serves {from}"
                )));
            }
        }
        if let Some(to) = to {
            if previous.as_deref() != Some(to) {
                return Err(AppError::conflict(format!(
                    "docs channel {product}/{slug} no longer goes back to {to}"
                )));
            }
        }
        let Some(previous) = previous else {
            return Ok(None);
        };
        sqlx::query(
            "UPDATE docs_channels
                 SET active_bundle = previous_bundle, previous_bundle = active_bundle
             WHERE product = $1 AND slug = $2",
        )
        .bind(product)
        .bind(slug)
        .execute(&mut *tx)
        .await
        .map_err(map)?;
        tx.commit().await.map_err(map)?;
        Ok(Some((previous, active)))
    }
}

/// How [`DocsBundlesRepo::record_and_activate`] sets up the channel.
#[derive(Debug, Clone, Copy)]
pub struct ChannelSettings<'a> {
    /// The switcher label; kept (or `new_label` for a new channel) when none.
    pub label: Option<&'a str>,
    /// The label of a new channel when `label` is none.
    pub new_label: &'a str,
    /// The switcher position; kept (or 0 for a new channel) when none.
    pub position: Option<i32>,
    /// Mark the channel as the product's latest; an existing mark is kept.
    pub latest: bool,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as `map_err(activation_error)`"
)]
fn activation_error(e: sqlx::Error) -> AppError {
    AppError::db(format!("docs activation failed: {e}"))
}

/// The import lock of one bundle id ([`DocsBundlesRepo::lock_import`]).
#[derive(Debug)]
pub struct ImportLock {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
}

impl ImportLock {
    /// Whether `bundle_id` is recorded, read under the lock.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure.
    pub async fn is_recorded(&mut self, bundle_id: &str) -> Result<bool, AppError> {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM docs_bundles WHERE bundle_id = $1)",
        )
        .bind(bundle_id)
        .fetch_one(&mut *self.tx)
        .await
        .map_err(|e| AppError::db(format!("docs bundle lookup failed: {e}")))
    }

    /// Records `b` and releases the lock.
    ///
    /// # Errors
    /// [`AppError::Db`] on failure (nothing is recorded).
    pub async fn insert(mut self, b: &NewDocsBundle<'_>) -> Result<(), AppError> {
        insert_bundle_in(&mut self.tx, b).await?;
        self.tx
            .commit()
            .await
            .map_err(|e| AppError::db(format!("docs bundle insert failed: {e}")))
    }
}

async fn insert_bundle_in(
    conn: &mut sqlx::PgConnection,
    b: &NewDocsBundle<'_>,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO docs_bundles
             (bundle_id, product, version, source_commit, page_count, bytes, state)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (bundle_id) DO NOTHING",
    )
    .bind(b.bundle_id)
    .bind(b.product)
    .bind(b.version)
    .bind(b.source_commit)
    .bind(b.page_count)
    .bind(b.bytes)
    .bind(b.state)
    .execute(&mut *conn)
    .await
    .map_err(|e| AppError::db(format!("docs bundle insert failed: {e}")))?;
    Ok(())
}

async fn upsert_channel_in(
    conn: &mut sqlx::PgConnection,
    product: &str,
    slug: &str,
    label: &str,
    position: i32,
    latest: bool,
) -> Result<(), AppError> {
    let map = |e: sqlx::Error| AppError::db(format!("docs channel write failed: {e}"));
    if latest {
        sqlx::query(
            "UPDATE docs_channels SET latest = FALSE
             WHERE product = $1 AND slug <> $2 AND latest",
        )
        .bind(product)
        .bind(slug)
        .execute(&mut *conn)
        .await
        .map_err(map)?;
    }
    sqlx::query(
        "INSERT INTO docs_channels (product, slug, label, position, latest)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (product, slug) DO UPDATE
             SET label = EXCLUDED.label, position = EXCLUDED.position,
                 latest = EXCLUDED.latest",
    )
    .bind(product)
    .bind(slug)
    .bind(label)
    .bind(position)
    .bind(latest)
    .execute(&mut *conn)
    .await
    .map_err(map)?;
    Ok(())
}

async fn activate_in(
    conn: &mut sqlx::PgConnection,
    product: &str,
    slug: &str,
    bundle_id: &str,
    gate: ActivationGate,
) -> Result<Activation, AppError> {
    let channel: Option<DocsChannelRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {CHANNEL_COLUMNS} FROM docs_channels
         WHERE product = $1 AND slug = $2 FOR UPDATE"
    )))
    .bind(product)
    .bind(slug)
    .fetch_optional(&mut *conn)
    .await
    .map_err(activation_error)?;
    let channel =
        channel.ok_or_else(|| AppError::not_found("docs channel", format!("{product}/{slug}")))?;
    let bundle: Option<(String, String)> =
        sqlx::query_as("SELECT product, state FROM docs_bundles WHERE bundle_id = $1 FOR UPDATE")
            .bind(bundle_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(activation_error)?;
    let (bundle_product, state) =
        bundle.ok_or_else(|| AppError::not_found("docs bundle", bundle_id))?;
    if bundle_product != product {
        return Err(AppError::validation(format!(
            "bundle {bundle_id} is for product {bundle_product}, not {product}"
        )));
    }
    if matches!(state.as_str(), "refused" | "failed") {
        return Err(AppError::validation(format!(
            "bundle {bundle_id} is {state} and cannot be served"
        )));
    }
    if gate == ActivationGate::Force && state == "uploaded" {
        return Err(AppError::validation(format!(
            "bundle {bundle_id} is uploaded; its HTML has not passed the sanitizer"
        )));
    }
    if gate == ActivationGate::Checked && !matches!(state.as_str(), "checked" | "active") {
        return Err(AppError::validation(format!(
            "bundle {bundle_id} is {state}; it must pass the check before it is served"
        )));
    }
    if channel.active_bundle.as_deref() == Some(bundle_id) {
        return Ok(Activation::Unchanged);
    }
    if channel.frozen {
        return Err(AppError::conflict(format!(
            "docs channel {product}/{slug} is frozen"
        )));
    }
    sqlx::query(
        "UPDATE docs_channels
             SET previous_bundle = active_bundle, active_bundle = $3
         WHERE product = $1 AND slug = $2",
    )
    .bind(product)
    .bind(slug)
    .bind(bundle_id)
    .execute(&mut *conn)
    .await
    .map_err(activation_error)?;
    sqlx::query("UPDATE docs_bundles SET state = 'active' WHERE bundle_id = $1")
        .bind(bundle_id)
        .execute(&mut *conn)
        .await
        .map_err(activation_error)?;
    // The channel write above bumped the counter and holds its row lock until the commit, so this is the value the
    // switch commits.
    let version: i64 = sqlx::query_scalar("SELECT version FROM docs_channels_version")
        .fetch_one(&mut *conn)
        .await
        .map_err(activation_error)?;
    Ok(Activation::Activated { version })
}
