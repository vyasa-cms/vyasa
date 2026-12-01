//! The `manifest.json` of a `vyasa-docs-bundle/2` bundle, as `vyasa-docs-build` writes it, and its `bundle_id`.
//!
//! The builder is its own workspace, so its types are not shared: this reads only the fields Vyasa serves from and
//! ignores the rest. The `bundle_id` is the sha256 of the manifest written with an empty id: object keys sorted at
//! every depth, `serde_json`'s pretty form, one trailing newline.

use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use vyasa_common::AppError;

/// The only bundle format this Vyasa serves.
pub const FORMAT: &str = "vyasa-docs-bundle/2";

/// A bundle's manifest.
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    /// Always [`FORMAT`].
    pub format: String,
    /// The sha256 of the manifest with this field empty.
    pub bundle_id: String,
    /// The product, the first path segment below `/docs` (`engine`).
    pub product: String,
    /// The product's display name.
    #[serde(default)]
    pub title: String,
    /// The docs version (`0.3`).
    pub version: String,
    /// The version's address segment (`0-3`); also the second folder of the archive.
    pub version_slug: String,
    /// The switcher label the builder suggests.
    #[serde(default)]
    pub label: String,
    /// Where the pages came from.
    pub source: Source,
    /// The number of pages.
    pub page_count: u64,
    /// The bytes of every file but the manifest.
    pub total_bytes: u64,
    /// The pages, every parent before its children.
    pub pages: Vec<PageEntry>,
    /// Every file but the manifest, with its size and sha256.
    pub files: Vec<FileEntry>,
}

/// The source of a bundle.
#[derive(Debug, Clone, Deserialize)]
pub struct Source {
    /// The repository URL.
    #[serde(default)]
    pub repo: String,
    /// The git ref built.
    #[serde(default, rename = "ref")]
    pub git_ref: String,
    /// The commit built.
    #[serde(default)]
    pub commit: String,
}

/// A page of the manifest.
#[derive(Debug, Clone, Deserialize)]
pub struct PageEntry {
    /// Below the version root (`guides/install`); empty for the root.
    pub path: String,
    /// Its page title.
    #[serde(default)]
    pub title: String,
}

/// A file of the manifest.
#[derive(Debug, Clone, Deserialize)]
pub struct FileEntry {
    /// Below the version folder, `/`-separated.
    pub path: String,
    /// Lower-case hex sha256.
    pub sha256: String,
    /// Bytes.
    pub size: u64,
}

fn refused(message: impl std::fmt::Display) -> AppError {
    AppError::validation(format!("docs bundle refused: {message}"))
}

impl Manifest {
    /// Parses `bytes` and checks the format and the `bundle_id`.
    ///
    /// # Errors
    /// A validation error when the manifest does not parse, is another format, or its id is not the sha256 of its
    /// own canonical form.
    pub fn parse(bytes: &[u8]) -> Result<Self, AppError> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| refused(format!("manifest.json: {e}")))?;
        let id = bundle_id_of(&value)?;
        let manifest: Self =
            serde_json::from_value(value).map_err(|e| refused(format!("manifest.json: {e}")))?;
        if manifest.format != FORMAT {
            return Err(refused(format!(
                "format {:?}, this Vyasa serves {FORMAT}",
                manifest.format
            )));
        }
        if manifest.bundle_id != id {
            return Err(refused(format!(
                "bundle_id {} is not the manifest's sha256 {id}",
                manifest.bundle_id
            )));
        }
        let pages = u64::try_from(manifest.pages.len()).unwrap_or(u64::MAX);
        if manifest.page_count != pages {
            return Err(refused(format!(
                "page_count {} but {pages} pages listed",
                manifest.page_count
            )));
        }
        Ok(manifest)
    }
}

/// The sha256 of `manifest` written with an empty `bundle_id`, as the builder computes it.
///
/// # Errors
/// A validation error when `manifest` is not an object.
pub fn bundle_id_of(manifest: &Value) -> Result<String, AppError> {
    let mut v = manifest.clone();
    let Some(obj) = v.as_object_mut() else {
        return Err(refused("manifest.json is not an object"));
    };
    obj.insert("bundle_id".to_owned(), Value::String(String::new()));
    let text = serde_json::to_string_pretty(&sorted(v))
        .map_err(|e| refused(format!("manifest.json: {e}")))?
        + "\n";
    Ok(hex::encode(Sha256::digest(text.as_bytes())))
}

/// Object keys in order, at every depth, whatever order the map type keeps.
pub(crate) fn sorted(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut items: Vec<(String, Value)> = m.into_iter().collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                items
                    .into_iter()
                    .map(|(k, v)| (k, sorted(v)))
                    .collect::<Map<_, _>>(),
            )
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sorted).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::docs_bundles::test_bundle::with_id;

    fn minimal() -> Value {
        json!({
            "format": FORMAT, "bundle_id": "", "product": "engine", "version": "0.3", "version_slug": "0-3",
            "source": { "repo": "r", "ref": "v0.3.0", "commit": "c" }, "page_count": 1, "total_bytes": 0,
            "pages": [{ "path": "", "title": "Root" }], "files": [],
        })
    }

    #[test]
    fn accepts_its_own_id() {
        let m = Manifest::parse(&with_id(minimal())).expect("valid");
        assert_eq!(m.product, "engine");
        assert_eq!(m.version_slug, "0-3");
        assert_eq!(m.source.git_ref, "v0.3.0");
        assert_eq!(m.bundle_id.len(), 64);
    }

    #[test]
    fn the_id_does_not_depend_on_key_order() {
        let a = bundle_id_of(&json!({"b": 1, "a": {"d": 2, "c": 3}})).expect("object");
        let b = bundle_id_of(&json!({"a": {"c": 3, "d": 2}, "b": 1})).expect("object");
        assert_eq!(a, b);
    }

    #[test]
    fn refuses_an_edited_manifest() {
        let text = String::from_utf8(with_id(minimal())).expect("utf8");
        let edited = text.replace("\"Root\"", "\"Edited\"");
        let err = Manifest::parse(edited.as_bytes()).expect_err("id no longer matches");
        assert!(err.to_string().contains("bundle_id"), "{err}");
    }

    #[test]
    fn refuses_another_format_and_a_wrong_page_count() {
        let mut v = minimal();
        v["format"] = json!("vyasa-docs-bundle/1");
        let err = Manifest::parse(&with_id(v)).expect_err("format /1");
        assert!(err.to_string().contains("format"), "{err}");
        let mut v = minimal();
        v["page_count"] = json!(2);
        let err = Manifest::parse(&with_id(v)).expect_err("count");
        assert!(err.to_string().contains("page_count"), "{err}");
        assert!(Manifest::parse(b"[]").is_err());
        assert!(Manifest::parse(b"not json").is_err());
    }
}
