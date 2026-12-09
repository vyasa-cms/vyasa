//! The in-memory channel map: per product its served versions and the bundle each one serves. Each request reads the
//! `docs_channels` version counter once and reloads the map when it moved, so an activation or rollback reaches every
//! instance on its next request (no LISTEN/NOTIFY, which a transaction pooler does not deliver).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use vyasa_common::AppError;
use vyasa_db::repo::docs_bundles::{DocsBundlesRepo, DocsChannelRow};

/// One served version of a product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    /// The address segment (`0-3`).
    pub slug: String,
    /// The switcher label.
    pub label: String,
    /// Its place in the switcher.
    pub position: i32,
    /// The version `/docs/<product>` goes to.
    pub latest: bool,
    /// The bundle it serves, when one is active.
    pub active_bundle: Option<String>,
    /// Takes no new activation.
    pub frozen: bool,
}

impl From<DocsChannelRow> for Channel {
    fn from(r: DocsChannelRow) -> Self {
        Self {
            slug: r.slug,
            label: r.label,
            position: r.position,
            latest: r.latest,
            active_bundle: r.active_bundle,
            frozen: r.frozen,
        }
    }
}

/// The channels of every product at one counter version.
#[derive(Debug, Clone, Default)]
pub struct ChannelMap {
    /// The `docs_channels_version` it was read at; `None` before the first read.
    pub version: Option<i64>,
    products: HashMap<String, Vec<Channel>>,
    /// Every bundle a channel serves or keeps as last-good.
    held: HashSet<String>,
}

/// What a `(product, slug)` resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolve<'a> {
    /// The product has no channel at that slug.
    NoChannel,
    /// The channel exists but serves no bundle yet.
    Inactive(&'a Channel),
    /// The channel serves `bundle_id`.
    Active {
        /// The channel.
        channel: &'a Channel,
        /// Its active bundle.
        bundle_id: &'a str,
    },
}

impl ChannelMap {
    /// The map of `rows`, read at `version`. Each product's channels are in switcher order (position, then slug).
    #[must_use]
    pub fn from_rows(version: i64, rows: Vec<DocsChannelRow>) -> Self {
        let mut products: HashMap<String, Vec<Channel>> = HashMap::new();
        let mut held = HashSet::new();
        for r in rows {
            held.extend(r.active_bundle.iter().chain(&r.previous_bundle).cloned());
            products
                .entry(r.product.clone())
                .or_default()
                .push(r.into());
        }
        for list in products.values_mut() {
            list.sort_by(|a, b| {
                a.position
                    .cmp(&b.position)
                    .then_with(|| a.slug.cmp(&b.slug))
            });
        }
        Self {
            version: Some(version),
            products,
            held,
        }
    }

    /// Every bundle a channel serves or keeps as its last-good (a rollback target): what a node keeps in memory.
    #[must_use]
    pub fn held_bundles(&self) -> HashSet<&str> {
        self.held.iter().map(String::as_str).collect()
    }

    /// The product's channels in switcher order (empty when it has none).
    #[must_use]
    pub fn channels(&self, product: &str) -> &[Channel] {
        self.products.get(product).map_or(&[], Vec::as_slice)
    }

    /// The products with at least one channel.
    pub fn products(&self) -> impl Iterator<Item = &str> {
        self.products.keys().map(String::as_str)
    }

    /// What `/docs/<product>/<slug>` serves.
    #[must_use]
    pub fn resolve(&self, product: &str, slug: &str) -> Resolve<'_> {
        match self.channels(product).iter().find(|c| c.slug == slug) {
            None => Resolve::NoChannel,
            Some(c) => match c.active_bundle.as_deref() {
                None => Resolve::Inactive(c),
                Some(id) => Resolve::Active {
                    channel: c,
                    bundle_id: id,
                },
            },
        }
    }

    /// The product's latest channel when it serves a bundle (where `/docs/<product>` redirects).
    #[must_use]
    pub fn latest_active(&self, product: &str) -> Option<&Channel> {
        self.channels(product)
            .iter()
            .find(|c| c.latest && c.active_bundle.is_some())
    }

    /// Every active bundle, the latest channels first, then in switcher order: the order a cold node unpacks in.
    #[must_use]
    pub fn active_bundles(&self) -> Vec<String> {
        let mut all: Vec<(&str, &Channel)> = self
            .products
            .iter()
            .flat_map(|(p, list)| list.iter().map(move |c| (p.as_str(), c)))
            .collect();
        all.sort_by(|a, b| {
            b.1.latest
                .cmp(&a.1.latest)
                .then_with(|| a.1.position.cmp(&b.1.position))
                .then_with(|| a.0.cmp(b.0))
                .then_with(|| a.1.slug.cmp(&b.1.slug))
        });
        let mut out: Vec<String> = Vec::new();
        for (_, c) in all {
            if let Some(id) = &c.active_bundle {
                if !out.contains(id) {
                    out.push(id.clone());
                }
            }
        }
        out
    }
}

/// The shared channel map of one instance.
#[derive(Debug, Default)]
pub struct Channels {
    map: RwLock<Arc<ChannelMap>>,
}

impl Channels {
    /// An empty map, read on the first [`Channels::current`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The map as last read, without asking the database.
    #[must_use]
    pub fn snapshot(&self) -> Arc<ChannelMap> {
        Arc::clone(
            &self
                .map
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Replaces the map when `version` is newer than the one held (or none is); returns whether it did.
    pub fn install(&self, map: ChannelMap) -> bool {
        let mut held = self
            .map
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if held.version.is_some() && held.version >= map.version {
            return false;
        }
        *held = Arc::new(map);
        true
    }

    /// The map at `version` (the counter the request read, folded into its options query): the held one when it is
    /// at that version, else read again from `repo`.
    ///
    /// # Errors
    /// A database error from the reload.
    pub async fn at(
        &self,
        version: i64,
        repo: &DocsBundlesRepo,
    ) -> Result<Arc<ChannelMap>, AppError> {
        let held = self.snapshot();
        if held.version == Some(version) {
            return Ok(held);
        }
        let (version, rows) = repo.channels_at_version().await?;
        self.install(ChannelMap::from_rows(version, rows));
        Ok(self.snapshot())
    }

    /// The current map: reads the counter, then as [`Channels::at`].
    ///
    /// # Errors
    /// A database error.
    pub async fn current(&self, repo: &DocsBundlesRepo) -> Result<Arc<ChannelMap>, AppError> {
        let version = repo.channels_version().await?;
        self.at(version, repo).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        product: &str,
        slug: &str,
        position: i32,
        latest: bool,
        active: Option<&str>,
    ) -> DocsChannelRow {
        DocsChannelRow {
            product: product.into(),
            slug: slug.into(),
            label: slug.into(),
            position,
            latest,
            active_bundle: active.map(Into::into),
            previous_bundle: None,
            frozen: false,
        }
    }

    fn map() -> ChannelMap {
        ChannelMap::from_rows(
            3,
            vec![
                row("engine", "0-2", 2, false, Some("b02")),
                row("engine", "0-3", 1, true, Some("b03")),
                row("engine", "next", 3, false, None),
                row("platform", "1-0", 1, true, Some("p10")),
                row("sarathi", "0-1", 1, true, None),
            ],
        )
    }

    #[test]
    fn resolves_each_state() {
        let m = map();
        assert_eq!(m.resolve("engine", "9-9"), Resolve::NoChannel);
        assert_eq!(m.resolve("nobody", "0-3"), Resolve::NoChannel);
        assert!(matches!(m.resolve("engine", "next"), Resolve::Inactive(c) if c.slug == "next"));
        assert!(matches!(
            m.resolve("engine", "0-2"),
            Resolve::Active {
                bundle_id: "b02",
                ..
            }
        ));
        let slugs: Vec<_> = m
            .channels("engine")
            .iter()
            .map(|c| c.slug.as_str())
            .collect();
        assert_eq!(slugs, ["0-3", "0-2", "next"]);
        assert_eq!(
            m.latest_active("engine").map(|c| c.slug.as_str()),
            Some("0-3")
        );
        assert_eq!(m.latest_active("sarathi"), None);
        assert!(m.channels("nobody").is_empty());
        let mut products: Vec<_> = m.products().collect();
        products.sort_unstable();
        assert_eq!(products, ["engine", "platform", "sarathi"]);
    }

    #[test]
    fn active_bundles_put_the_latest_first() {
        assert_eq!(map().active_bundles(), ["b03", "p10", "b02"]);
    }

    #[test]
    fn install_keeps_the_newest_version() {
        let c = Channels::new();
        assert_eq!(c.snapshot().version, None);
        assert!(c.install(map()));
        assert!(!c.install(ChannelMap::from_rows(2, vec![])));
        assert!(!c.install(ChannelMap::from_rows(3, vec![])));
        assert_eq!(c.snapshot().channels("engine").len(), 3);
        assert!(c.install(ChannelMap::from_rows(4, vec![])));
        assert!(c.snapshot().channels("engine").is_empty());
    }

    #[test]
    fn the_held_bundles_are_the_active_and_last_good_ones() {
        let mut a = row("engine", "0-3", 0, true, Some("aaa"));
        a.previous_bundle = Some("old".into());
        let map = ChannelMap::from_rows(
            1,
            vec![
                a,
                row("engine", "0-2", 1, false, None),
                row("platform", "1-0", 0, true, Some("ppp")),
            ],
        );
        let held = map.held_bundles();
        assert_eq!(held, HashSet::from(["aaa", "old", "ppp"]));
    }
}
