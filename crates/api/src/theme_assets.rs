//! Serving the CSS and JavaScript a theme ships with itself.
//!
//! Themes could set design tokens and compose layouts, but could not
//! style anything the tokens did not already describe, nor add a line of
//! behaviour — the largest practical limit on how far a theme could go. A
//! plugin could ship assets; a theme could not.
//!
//! Content-addressed like plugin assets: the URL is the hash of the bytes,
//! so republishing identical CSS does not invalidate a visitor's cache and
//! a change is picked up the instant it lands.
//!
//! Unlike a plugin package, a `.vytheme` carries no signature — an
//! administrator with `manage_themes` uploaded it, the same trust that
//! already lets them write site-wide custom CSS. Script is a step beyond
//! that and is bounded, served from this origin, and versioned with the
//! theme, so rolling a theme back rolls its script back too.

use sha2::{Digest as _, Sha256};

use crate::state::AppState;

/// One served theme asset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    /// File contents.
    pub body: String,
    /// MIME type.
    pub content_type: &'static str,
}

/// Stores the pictures and fonts a parsed package bundles against the
/// theme version that was just inserted.
///
/// # Errors
/// [`vyasa_common::AppError::Db`] on failure.
pub async fn store_files(
    state: &AppState,
    theme_id: i64,
    files: &[vyasa_themes::package::ThemeFile],
) -> Result<(), vyasa_common::AppError> {
    if files.is_empty() {
        return Ok(());
    }
    let inputs: Vec<vyasa_db::repo::ThemeFileInput> = files
        .iter()
        .map(|f| vyasa_db::repo::ThemeFileInput {
            path: f.path.clone(),
            content_type: f.content_type.to_owned(),
            sha256: hex::encode(Sha256::digest(&f.bytes)),
            bytes: f.bytes.clone(),
        })
        .collect();
    state.themes.put_files(theme_id, &inputs).await
}

/// A bundled file of the active theme, by its path under `assets/`.
///
/// Path-addressed rather than content-addressed, because a stylesheet
/// refers to `url(images/hero.jpg)` relative to its own URL and a font
/// face to `/theme-assets/fonts/…`; the ETag carries the content hash
/// so a revalidation after a theme change is cheap.
pub async fn lookup_file(state: &AppState, path: &str) -> Option<vyasa_db::repo::ThemeFileRow> {
    if !vyasa_themes::package::valid_bundled_path(path) {
        return None;
    }
    if let Some(active) = state.themes.get_active().await.ok().flatten() {
        if let Ok(Some(row)) = state.themes.file(active.id, path).await {
            return Some(row);
        }
    }
    None
}

/// Give preview images and fonts an explicit version, avoiding collisions
/// with the active theme. Also used on CSS before caching preview styles.
#[must_use]
pub fn preview_urls(html: &str, theme_id: Option<i64>) -> String {
    let Some(id) = theme_id else {
        return html.to_owned();
    };
    html.replace(
        "/theme-assets/images/",
        &format!("/theme-assets/version/{id}/images/"),
    )
    .replace(
        "/theme-assets/fonts/",
        &format!("/theme-assets/version/{id}/fonts/"),
    )
}

/// Serve the exact unsaved CSS and JS through authenticated, bounded preview
/// storage. Live asset lookup deliberately knows only the active version.
///
/// # Errors
/// Invalid or oversized asset documents.
pub fn preview_head(
    state: &AppState,
    assets: Option<&serde_json::Value>,
    theme_id: Option<i64>,
) -> Result<String, String> {
    use std::fmt::Write as _;
    let assets: vyasa_themes::studio::ThemeAssets = assets
        .cloned()
        .filter(|v| !v.is_null())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| format!("assets: {e}"))?
        .unwrap_or_default();
    assets.validate()?;
    let mut head = String::new();
    for (ext, body, content_type) in [
        (
            "css",
            preview_urls(&assets.css, theme_id),
            "text/css; charset=utf-8",
        ),
        ("js", assets.js, "text/javascript; charset=utf-8"),
    ] {
        if body.trim().is_empty() {
            continue;
        }
        let hash = hex::encode(Sha256::digest(body.as_bytes()));
        let name = format!("{hash}.{ext}");
        state
            .preview_assets
            .insert(name.clone(), Asset { body, content_type });
        if ext == "css" {
            // Keep relative url(images/...) and url(fonts/...) references
            // under the same version as the preview stylesheet.
            let path = theme_id.map_or_else(
                || format!("/theme-assets/preview/{name}"),
                |id| format!("/theme-assets/version/{id}/preview-{name}"),
            );
            let _ = write!(head, "<link rel=\"stylesheet\" href=\"{path}\">");
        } else {
            let _ = write!(
                head,
                "<script src=\"/theme-assets/preview/{name}\" defer></script>"
            );
        }
    }
    Ok(head)
}

/// The bundled files of a theme version with the version their URLs carry
/// on a page: the first 16 hex digits of each file's SHA-256, as the web
/// app manifest link already uses.
///
/// # Errors
/// [`vyasa_common::AppError::Db`] on failure.
pub async fn file_versions(
    state: &AppState,
    theme_id: i64,
) -> Result<Vec<vyasa_themes::ThemeFileVersion>, vyasa_common::AppError> {
    Ok(state
        .themes
        .files_meta(theme_id)
        .await?
        .into_iter()
        .map(|f| vyasa_themes::ThemeFileVersion {
            version: f
                .sha256
                .get(..FILE_VERSION_LEN)
                .unwrap_or(&f.sha256)
                .to_owned(),
            path: f.path,
        })
        .collect())
}

/// Hex digits of a file's SHA-256 in its `?v=`.
const FILE_VERSION_LEN: usize = 16;

/// Whether `?v=<v>` names the file whose SHA-256 is `sha256`: the prefix
/// [`file_versions`] links it with, nothing shorter.
#[must_use]
pub fn names_file(v: &str, sha256: &str) -> bool {
    v.len() == FILE_VERSION_LEN && sha256.get(..FILE_VERSION_LEN) == Some(v)
}

/// One of a theme's own assets as it is served: the stylesheet or the
/// script, under the content hash of its served bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedAsset {
    /// The first 16 hex digits of the SHA-256 of `asset.body`.
    pub hash: String,
    /// `css` or `js`.
    pub ext: &'static str,
    /// The bytes and their type.
    pub asset: Asset,
}

/// What is served for a theme's assets document, stylesheet first.
///
/// Computed once per bundle and kept with it, so the URL a page links and
/// the body the route answers always come from the same snapshot of the
/// theme's files. A file changed later rebuilds the bundle and relinks
/// pages; a page still linking the old hash gets the current body under a
/// short cache policy (`find_kind`), never a 404.
#[must_use]
pub fn served_assets(
    assets: Option<&serde_json::Value>,
    files: &[vyasa_themes::ThemeFileVersion],
) -> Vec<ServedAsset> {
    let Some(assets) = assets else {
        return Vec::new();
    };
    [
        ("css", "text/css; charset=utf-8"),
        ("js", "text/javascript; charset=utf-8"),
    ]
    .into_iter()
    .filter_map(|(ext, content_type)| {
        let body = served_body(assets, ext, files)?;
        Some(ServedAsset {
            hash: hex::encode(&Sha256::digest(body.as_bytes())[..8]),
            ext,
            asset: Asset { body, content_type },
        })
    })
    .collect()
}

/// The `<head>` tags for a theme's served assets.
///
/// Returns the empty string when the theme ships neither, so a theme that
/// uses only tokens costs nothing. The stylesheet's URL hashes what is
/// served for it, which carries the versions of the files it names, so a
/// changed font gives the stylesheet a new URL too.
#[must_use]
pub fn head_tags(served: &[ServedAsset]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for a in served {
        let _ = if a.ext == "css" {
            write!(
                out,
                "\n<link rel=\"stylesheet\" href=\"/theme-assets/{}.css\">",
                a.hash
            )
        } else {
            write!(
                out,
                "\n<script src=\"/theme-assets/{}.js\" defer></script>",
                a.hash
            )
        };
    }
    out
}

/// What is served for one half, when it holds anything: the stylesheet
/// with its bundled files' URLs versioned (relative ones too, since it is
/// served from `/theme-assets/`), the script as stored.
fn served_body(
    assets: &serde_json::Value,
    key: &str,
    files: &[vyasa_themes::ThemeFileVersion],
) -> Option<String> {
    let body = assets.get(key)?.as_str()?;
    if body.trim().is_empty() {
        return None;
    }
    Some(if key == "css" {
        vyasa_themes::version_theme_urls(body, files, true)
    } else {
        body.to_owned()
    })
}

/// The served asset a `/theme-assets/<hash>.<ext>` URL names, from the
/// bundle's snapshot.
#[must_use]
pub fn find<'a>(served: &'a [ServedAsset], hash: &str, ext: &str) -> Option<&'a ServedAsset> {
    served.iter().find(|a| a.hash == hash && a.ext == ext)
}

/// The served asset of one kind (`css` or `js`), whatever its hash: a bundle
/// serves at most one of each.
#[must_use]
pub fn find_kind<'a>(served: &'a [ServedAsset], ext: &str) -> Option<&'a ServedAsset> {
    served.iter().find(|a| a.ext == ext)
}

#[cfg(test)]
mod tests {
    use super::{find, find_kind, head_tags, names_file, served_assets};
    use serde_json::{json, Value};
    use vyasa_themes::ThemeFileVersion;

    fn head(assets: Option<&Value>, files: &[ThemeFileVersion]) -> String {
        head_tags(&served_assets(assets, files))
    }

    fn hash_of(assets: &Value, ext: &str, files: &[ThemeFileVersion]) -> Option<String> {
        served_assets(Some(assets), files)
            .into_iter()
            .find(|a| a.ext == ext)
            .map(|a| a.hash)
    }

    #[test]
    fn a_theme_with_no_assets_costs_nothing() {
        assert_eq!(head(None, &[]), "");
        assert_eq!(head(Some(&json!({})), &[]), "");
        // Whitespace is not a stylesheet.
        assert_eq!(head(Some(&json!({"css": "  \n"})), &[]), "");
    }

    #[test]
    fn tags_are_content_addressed_and_styles_precede_scripts() {
        let tags = head(Some(&json!({"css": "body{}", "js": "console.log(1)"})), &[]);
        let css_at = tags.find("stylesheet").expect("a stylesheet");
        let js_at = tags.find("<script").expect("a script");
        assert!(css_at < js_at, "{tags}");
        assert!(tags.contains("defer"), "{tags}");

        // The same bytes give the same URL, so republishing an unchanged
        // stylesheet does not bust a visitor's year-long cache entry.
        let again = head(Some(&json!({"css": "body{}", "js": "console.log(1)"})), &[]);
        assert_eq!(tags, again);
        let changed = head(Some(&json!({"css": "body{color:red}"})), &[]);
        assert_ne!(tags, changed);
    }

    #[test]
    fn each_half_is_hashed_on_its_own() {
        let assets = json!({"css": "a{}", "js": "b()"});
        assert_ne!(hash_of(&assets, "css", &[]), hash_of(&assets, "js", &[]));
        assert!(hash_of(&assets, "nope", &[]).is_none());
        assert!(hash_of(&json!({"css": ""}), "css", &[]).is_none());
    }

    #[test]
    fn the_stylesheet_url_follows_the_files_it_names() {
        let assets = json!({"css": "@font-face{src:url(fonts/a.woff2)}"});
        let font = |version: &str| ThemeFileVersion {
            path: "fonts/a.woff2".into(),
            version: version.into(),
        };
        let one = head(Some(&assets), &[font("1111111111111111")]);
        let two = head(Some(&assets), &[font("2222222222222222")]);
        assert_ne!(one, two, "a changed font gives the stylesheet a new URL");
        assert_eq!(one, head(Some(&assets), &[font("1111111111111111")]));
    }

    #[test]
    fn the_linked_url_finds_the_body_it_was_hashed_from() {
        let assets = json!({"css": "body{background:url(images/a.jpg)}", "js": "b()"});
        let files = [ThemeFileVersion {
            path: "images/a.jpg".into(),
            version: "1111111111111111".into(),
        }];
        let served = served_assets(Some(&assets), &files);
        let tags = head_tags(&served);
        for a in &served {
            assert!(
                tags.contains(&format!("/theme-assets/{}.{}", a.hash, a.ext)),
                "{tags}"
            );
            assert_eq!(find(&served, &a.hash, a.ext), Some(a));
        }
        let css = find(&served, &served[0].hash, "css").expect("the stylesheet");
        assert!(
            css.asset.body.contains("images/a.jpg?v=1111111111111111"),
            "{}",
            css.asset.body
        );
        assert!(find(&served, &served[0].hash, "js").is_none());
        assert!(find(&served, "0000000000000000", "css").is_none());
        assert_eq!(find_kind(&served, "css"), Some(&served[0]));
        assert_eq!(
            find_kind(&served, "js").map(|a| a.ext),
            served.iter().find(|a| a.ext == "js").map(|a| a.ext)
        );
        assert!(find_kind(&served, "png").is_none());
    }

    #[test]
    fn only_the_linked_prefix_names_a_file() {
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(names_file("0123456789abcdef", sha));
        assert!(!names_file("0123456789abcdee", sha));
        assert!(!names_file("0123", sha));
        assert!(!names_file(sha, sha));
    }
}
