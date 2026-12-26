//! The checks of the verify job (docs bundles stage 2b, step 2; design section 5, step 2) that need no search index.
//!
//! [`check_archive`] unpacks the stored archive with every limit of [`super::unpack`] (file hashes, manifest schema,
//! path safety, the streamed size bound) and then reads every `pages/**/*.html` and `nav/**/*.html` back through the
//! site's docs sanitizer (`vyasa_themes::sanitize_docs_html`): a file that the sanitizer would change is refused. The
//! builder writes HTML that is already a fixed point of that policy, so a bundle passes unchanged; one that does not
//! was built by something else (or CI was compromised), and serving it would put HTML on the site the policy never saw.
//! Refusing, rather than writing the sanitized form into the cache, keeps every node's copy identical to the stored
//! archive: another node unpacks the same archive and never runs this job.
//!
//! The sanitizer is passed in because it lives in `vyasa-themes`, which depends on this crate.

use std::path::Path;

use vyasa_common::AppError;

use super::manifest::Manifest;
use super::unpack::unpack;

/// The folders whose HTML the site serves inside its own pages.
pub const HTML_FOLDERS: [&str; 2] = ["pages", "nav"];

/// How many characters around the first difference a refusal quotes.
const QUOTE: usize = 60;

fn refused(message: impl std::fmt::Display) -> AppError {
    AppError::validation(format!("docs bundle refused: {message}"))
}

fn io(what: &Path, e: &std::io::Error) -> AppError {
    AppError::internal_msg(format!("docs bundle verify: {}: {e}", what.display()))
}

/// Unpacks `archive` into `cache/<bundle_id>/` (it must be that bundle) and checks its HTML with `sanitize`. Returns
/// the manifest and the number of HTML files checked.
///
/// # Errors
/// A validation error ("docs bundle refused: …") for a bundle that breaks an unpack limit or holds HTML the
/// sanitizer changes: the caller marks it `refused`. An internal error when the cache cannot be read or written: the
/// bundle stays as it was and the job can run again.
pub fn check_archive(
    archive: &[u8],
    cache: &Path,
    bundle_id: &str,
    sanitize: &dyn Fn(&str) -> String,
) -> Result<(Manifest, usize), AppError> {
    let manifest = unpack(archive, cache, Some(bundle_id))?;
    let checked = check_html(&cache.join(bundle_id), sanitize)?;
    Ok((manifest, checked))
}

/// Checks every `.html` file below the [`HTML_FOLDERS`] of the unpacked bundle at `dir`, in path order, and returns
/// how many there were.
///
/// # Errors
/// A validation error naming the first file that is not UTF-8 or that `sanitize` changes; an internal error when
/// the folder cannot be read.
pub fn check_html(dir: &Path, sanitize: &dyn Fn(&str) -> String) -> Result<usize, AppError> {
    let mut files = Vec::new();
    for folder in HTML_FOLDERS {
        collect_html(&dir.join(folder), folder, &mut files)?;
    }
    files.sort();
    for rel in &files {
        let path = dir.join(rel);
        let bytes = std::fs::read(&path).map_err(|e| io(&path, &e))?;
        let text = String::from_utf8(bytes).map_err(|_| refused(format!("{rel} is not UTF-8")))?;
        let clean = sanitize(&text);
        if clean != text {
            return Err(refused(format!(
                "{rel} is not a fixed point of the site's HTML policy: {}",
                first_difference(&text, &clean)
            )));
        }
    }
    Ok(files.len())
}

/// The `.html` files below `dir` as paths relative to the bundle (`<prefix>/…`); a missing folder has none.
fn collect_html(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<(), AppError> {
    let mut stack = vec![(dir.to_path_buf(), prefix.to_owned())];
    while let Some((at, rel)) = stack.pop() {
        let entries = match std::fs::read_dir(&at) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io(&at, &e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| io(&at, &e))?;
            let kind = entry.file_type().map_err(|e| io(&entry.path(), &e))?;
            // The unpack wrote these names after checking them, so they are UTF-8.
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = format!("{rel}/{name}");
            if kind.is_dir() {
                stack.push((entry.path(), child));
            } else if kind.is_file()
                && Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
            {
                out.push(child);
            }
        }
    }
    Ok(())
}

/// Where `got` first differs from `want`, with a little of each around it.
fn first_difference(got: &str, want: &str) -> String {
    let at = got
        .char_indices()
        .zip(want.chars())
        .find(|((_, a), b)| a != b)
        .map_or_else(|| got.len().min(want.len()), |((i, _), _)| i);
    let from = got.floor_char_boundary(at.saturating_sub(QUOTE / 2));
    let quote = |s: &str| -> String { s.get(from..).unwrap_or("").chars().take(QUOTE).collect() };
    format!(
        "at byte {at} it reads {:?}, the policy makes it {:?}",
        quote(got),
        quote(want)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_bundles::test_bundle::bundle;

    fn sanitize(html: &str) -> String {
        vyasa_themes::sanitize_docs_html(html)
    }

    /// HTML as the builder writes it: already through the policy.
    fn clean(html: &str) -> String {
        sanitize(html)
    }

    #[test]
    fn a_bundle_of_policy_html_passes() {
        let page = clean(
            r#"<h2 id="vy-h-1">A</h2><p>See <a href="/docs/engine/0-3/b">b</a>.</p><pre><code class="language-sql">SELECT 1</code></pre>"#,
        );
        let nav = clean(r#"<ul><li><a href="/docs/engine/0-3/">Home</a></li></ul>"#);
        assert!(
            page.contains("id=\"vy-h-1\""),
            "heading anchors kept: {page}"
        );
        assert_eq!(sanitize(&page), page, "the policy is idempotent");
        let (id, bytes) = bundle(
            "0-3",
            &[
                ("pages/_root.html", page.as_str()),
                ("pages/_root.json", r#"{"title":"Root"}"#),
                ("pages/guides/b.html", page.as_str()),
                ("pages/guides/b.json", r#"{"title":"B"}"#),
                ("nav/guides.html", nav.as_str()),
                ("search/docs.jsonl", "{}\n"),
            ],
        );
        let cache = tempfile::tempdir().expect("tempdir");
        let (m, checked) = check_archive(&bytes, cache.path(), &id, &sanitize).expect("verified");
        assert_eq!(m.bundle_id, id);
        assert_eq!(
            checked, 3,
            "two pages and one nav file; the corpus is not HTML"
        );
    }

    #[test]
    fn html_the_policy_changes_is_refused_and_named() {
        let cache = tempfile::tempdir().expect("tempdir");
        for (path, html) in [
            ("pages/a.html", r"<p>x</p><script>alert(1)</script>"),
            ("pages/deep/b.html", r#"<p onclick="x()">x</p>"#),
            ("nav/s.html", r#"<a href="javascript:alert(1)">x</a>"#),
            // Only the renderer's heading anchors keep their id; any other would shadow a theme's element.
            ("pages/c.html", r#"<h2 id="main">x</h2>"#),
        ] {
            let meta = path
                .strip_suffix(".html")
                .filter(|_| path.starts_with("pages/"))
                .map(|p| format!("{p}.json"));
            let mut files = vec![
                ("pages/_root.html", "<p>r</p>"),
                ("pages/_root.json", r#"{"title":"R"}"#),
                (path, html),
            ];
            if let Some(meta) = &meta {
                files.push((meta.as_str(), r#"{"title":"P"}"#));
            }
            let (id, bytes) = bundle("0-3", &files);
            let err = check_archive(&bytes, cache.path(), &id, &sanitize).expect_err(path);
            let msg = err.to_string();
            assert!(msg.contains("docs bundle refused"), "{msg}");
            assert!(msg.contains(path), "{msg}");
            assert!(matches!(err, AppError::Validation { .. }), "{msg}");
        }
    }

    #[test]
    fn a_bundle_that_breaks_an_unpack_limit_is_refused() {
        let (_, bytes) = bundle("0-3", &[("pages/_root.html", "<p>r</p>")]);
        let cache = tempfile::tempdir().expect("tempdir");
        let other = "b".repeat(64);
        let err = check_archive(&bytes, cache.path(), &other, &sanitize).expect_err("wrong id");
        assert!(matches!(err, AppError::Validation { .. }), "{err}");
        assert!(
            !cache.path().join(&other).exists(),
            "nothing unpacked under the asked id"
        );
    }

    #[test]
    fn non_utf8_html_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("pages")).expect("mkdir");
        std::fs::write(dir.path().join("pages/a.html"), [0xff, 0xfe]).expect("write");
        let err = check_html(dir.path(), &sanitize).expect_err("not utf-8");
        assert!(
            err.to_string().contains("pages/a.html is not UTF-8"),
            "{err}"
        );
    }

    #[test]
    fn the_difference_is_quoted_on_char_boundaries() {
        let msg = first_difference("ééé<b>x</b>", "ééé<i>x</i>");
        assert!(msg.contains("at byte 7"), "{msg}");
        assert!(msg.contains("<b>") && msg.contains("<i>"), "{msg}");
        assert!(first_difference("abc", "abcd").contains("at byte 3"));
    }
}
