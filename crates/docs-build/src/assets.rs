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
                let path = b["attrs"]["url"]
                    .as_str()
                    .and_then(|u| u.strip_prefix(raw))
                    .map(crate::percent_decode);
                if let Some(path) = path {
                    match read(&path) {
                        Ok(bytes) => {
                            let name = format!("{}{}", crate::pack::sha256(&bytes), ext(&path));
                            b["attrs"]["url"] = Value::String(format!("{base}/_assets/{name}"));
                            self.files.insert(name, bytes);
                        }
                        Err(e) => bad.push(format!("image {path}: {e}")),
                    }
                }
            }
            if let Some(kids) = b.get_mut("children").and_then(Value::as_array_mut) {
                self.walk(kids, raw, base, read, bad);
            }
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
    }

    #[test]
    fn extensions() {
        assert_eq!(ext("a/b.SVG"), ".svg");
        assert_eq!(ext("a/.hidden"), "");
        assert_eq!(ext("a/b"), "");
        assert_eq!(ext("a/b.tar-gz"), "");
    }
}
