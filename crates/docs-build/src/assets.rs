//! Images a page shows from its own repository, copied into the bundle: `assets/<sha256>.<ext>`, served at
//! `<version url>/_assets/<sha256>.<ext>`. The importer points a relative image at
//! `https://raw.githubusercontent.com/<owner>/<repo>/<commit>/<path>`; the builder reads that blob at the commit
//! instead, so a bundle never loads images from GitHub, and an image that is not in the repository fails the build.
//! Images from other hosts are left as written.

use std::collections::BTreeMap;

use serde_json::Value;

/// The images of one version, by file name (`<sha256>.<ext>`).
#[derive(Default)]
pub struct Assets {
    /// File name to bytes.
    pub files: BTreeMap<String, Vec<u8>>,
}

impl Assets {
    /// Rewrites every `image` block (at any depth) whose `url` starts with `raw` (the repository's raw address at
    /// the commit, ending in `/`) to the bundle copy below `base`. `read` returns a repository path's bytes.
    ///
    /// # Errors
    /// Each image `read` cannot find, one per line.
    pub fn rewrite(
        &mut self,
        blocks: &mut [Value],
        raw: &str,
        base: &str,
        read: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> Result<(), String> {
        let mut bad = Vec::new();
        self.walk(blocks, raw, base, read, &mut bad);
        if bad.is_empty() {
            Ok(())
        } else {
            Err(bad.join("\n"))
        }
    }

    fn walk(
        &mut self,
        blocks: &mut [Value],
        raw: &str,
        base: &str,
        read: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>,
        bad: &mut Vec<String>,
    ) {
        for b in blocks {
            if b["kind"] == "image" {
                self.rewrite_attr(b, "url", raw, base, read, bad);
                self.rewrite_attr(b, "darkUrl", raw, base, read, bad);
            }
            if let Some(kids) = b.get_mut("children").and_then(Value::as_array_mut) {
                self.walk(kids, raw, base, read, bad);
            }
        }
    }

    fn rewrite_attr(
        &mut self,
        block: &mut Value,
        key: &str,
        raw: &str,
        base: &str,
        read: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>,
        bad: &mut Vec<String>,
    ) {
        let path = block["attrs"][key]
            .as_str()
            .and_then(|u| u.strip_prefix(raw))
            .map(crate::percent_decode);
        let Some(path) = path else {
            return;
        };
        match read(&path) {
            Ok(bytes) => {
                let name = format!("{}{}", crate::pack::sha256(&bytes), ext(&path));
                block["attrs"][key] = Value::String(format!("{base}/_assets/{name}"));
                self.files.insert(name, bytes);
            }
            Err(e) => bad.push(format!("image {path}: {e}")),
        }
    }
}

/// `.png` for `img/a.PNG`; empty when the name has no plain extension.
fn ext(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, e))
            if !stem.is_empty()
                && !e.is_empty()
                && e.len() <= 8
                && e.bytes().all(|c| c.is_ascii_alphanumeric()) =>
        {
            format!(".{}", e.to_ascii_lowercase())
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repository_images_become_bundle_assets() {
        let raw = "https://raw.githubusercontent.com/o/r/abc/";
        let mut blocks = vec![
            json!({ "kind": "image", "attrs": { "url": format!("{raw}docs/img/a%20b.PNG"), "alt": "a" } }),
            json!({ "kind": "group", "attrs": {}, "children": [
                { "kind": "image", "attrs": { "url": format!("{raw}docs/img/copy.png") } },
                { "kind": "image", "attrs": { "url": "https://example.com/x.png" } },
            ] }),
        ];
        let mut assets = Assets::default();
        let mut read = |p: &str| match p {
            "docs/img/a b.PNG" | "docs/img/copy.png" => Ok(b"png".to_vec()),
            _ => Err("not in the repository".to_owned()),
        };
        assert!(assets
            .rewrite(&mut blocks, raw, "/docs/e/1", &mut read)
            .is_ok());
        let sum = crate::pack::sha256(b"png");
        assert_eq!(
            blocks[0]["attrs"]["url"],
            format!("/docs/e/1/_assets/{sum}.png")
        );
        assert_eq!(
            blocks[1]["children"][0]["attrs"]["url"],
            format!("/docs/e/1/_assets/{sum}.png")
        );
        assert_eq!(
            blocks[1]["children"][1]["attrs"]["url"],
            "https://example.com/x.png"
        );
        assert_eq!(assets.files.len(), 1);

        let mut missing =
            vec![json!({ "kind": "image", "attrs": { "url": format!("{raw}docs/gone.svg") } })];
        let e = assets
            .rewrite(&mut missing, raw, "/docs/e/1", &mut read)
            .err()
            .unwrap_or_default();
        assert_eq!(e, "image docs/gone.svg: not in the repository");

        // Both light (`url`) and dark (`darkUrl`) repo images are copied and rewritten,
        // while external URLs are left untouched.
        let mut pair = vec![
            json!({
                "kind": "image",
                "attrs": {
                    "url": format!("{raw}docs/img/light.svg"),
                    "darkUrl": format!("{raw}docs/img/dark.svg"),
                    "alt": "arch"
                }
            }),
            json!({
                "kind": "image",
                "attrs": {
                    "url": "https://other.example/light.svg",
                    "darkUrl": "https://other.example/dark.svg"
                }
            }),
        ];
        let mut read_pair = |p: &str| match p {
            "docs/img/light.svg" => Ok(b"light".to_vec()),
            "docs/img/dark.svg" => Ok(b"dark".to_vec()),
            _ => Err("not in the repository".to_owned()),
        };
        assert!(assets
            .rewrite(&mut pair, raw, "/docs/e/1", &mut read_pair)
            .is_ok());
        assert_eq!(
            pair[0]["attrs"]["url"],
            format!("/docs/e/1/_assets/{}.svg", crate::pack::sha256(b"light"))
        );
        assert_eq!(
            pair[0]["attrs"]["darkUrl"],
            format!("/docs/e/1/_assets/{}.svg", crate::pack::sha256(b"dark"))
        );
        assert_eq!(pair[1]["attrs"]["url"], "https://other.example/light.svg");
        assert_eq!(
            pair[1]["attrs"]["darkUrl"],
            "https://other.example/dark.svg"
        );

        let mut missing_dark = vec![json!({
            "kind": "image",
            "attrs": {
                "url": format!("{raw}docs/img/light.svg"),
                "darkUrl": format!("{raw}docs/img/no-dark.svg")
            }
        })];
        let dark_err = assets
            .rewrite(&mut missing_dark, raw, "/docs/e/1", &mut read_pair)
            .err()
            .unwrap_or_default();
        assert_eq!(dark_err, "image docs/img/no-dark.svg: not in the repository");

        let mut missing_both = vec![json!({
            "kind": "image",
            "attrs": {
                "url": format!("{raw}docs/img/no-light.svg"),
                "darkUrl": format!("{raw}docs/img/no-dark.svg")
            }
        })];
        let both_err = assets
            .rewrite(&mut missing_both, raw, "/docs/e/1", &mut read_pair)
            .err()
            .unwrap_or_default();
        assert_eq!(
            both_err,
            "image docs/img/no-light.svg: not in the repository\nimage docs/img/no-dark.svg: not in the repository"
        );
    }

    #[test]
    fn extensions() {
        assert_eq!(ext("a/b.SVG"), ".svg");
        assert_eq!(ext("a/.hidden"), "");
        assert_eq!(ext("a/b"), "");
        assert_eq!(ext("a/b.tar-gz"), "");
    }
}
