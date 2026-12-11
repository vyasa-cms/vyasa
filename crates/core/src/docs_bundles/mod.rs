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
pub mod html;
pub mod import;
pub mod manifest;
pub mod preview;
pub mod unpack;
pub mod verify;
pub mod warm;

#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub mod test_bundle;

pub use activate::{activate_archive, activate_unpacked, check_unpacked, ActivateRequest};
pub use cache::{Cache, Lookup, Page, Scope};
pub use channels::{Channel, ChannelMap, Channels, Resolve};
pub use chrome::{chrome, Chrome, Context};
pub use import::{import, Imported};
pub use manifest::{Header, Manifest};
pub use unpack::is_bundle_id;
