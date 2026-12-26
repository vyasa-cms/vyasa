//! Rules against duplicate and unwanted submissions. Pure: no I/O, no SQL.

pub mod url;

pub use url::{canonicalize, CanonicalUrl};
