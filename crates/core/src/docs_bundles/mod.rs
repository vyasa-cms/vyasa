//! Docs bundles: versioned docs built in CI (`vyasa-docs-bundle/2`) and served by lookup (docs bundles stage 2a).
//!
//! A bundle is a verified `tar.zst` kept in media storage under `docs-bundles/<bundle_id>.tar.zst` and unpacked once
//! into the node's cache folder. The `docs_channels` table says which bundle each served version of a product shows;
//! [`channels::Channels`] keeps it in memory and reloads it when its version counter moves. The public routes are in
//! `vyasa-api`, behind the `VYASA_DOCS_BUNDLES` flag.

pub mod activate;
pub mod cache;
pub mod channels;
pub mod check;
pub mod chrome;
pub mod import;
pub mod manifest;
pub mod preview;
pub mod unpack;
pub mod verify;
pub mod warm;

#[cfg(test)]
pub(crate) mod test_bundle;

pub use activate::{activate_unpacked, check_unpacked, ActivateRequest};
pub use cache::{is_bundle_id, Cache, Lookup, Page, Scope};
pub use channels::{Channel, ChannelMap, Channels, Resolve};
pub use chrome::{chrome, Chrome, Context};
pub use import::{import, Imported};
pub use manifest::{Header, Manifest};
