//! The cache folder `$DATA/docs-cache/`: one folder per unpacked bundle, named by its `bundle_id`, and page lookup
//! in it. A bundle's page set and `redirects.json` are read once and kept (a few MB for 30,000 pages); page bodies
//! are read from disk on each request.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use vyasa_common::AppError;

use super::manifest::{read_listing, Header};
use super::unpack::{boot_id, is_bundle_id, is_proven, read_manifest_file, safe_segments};

/// A page read from a bundle.
#[derive(Debug, Clone)]
pub struct Page {
    /// The content body (`pages/<path>.html`): sanitized block HTML, no layout.
    pub html: String,
    /// Its metadata (`pages/<path>.json`): title, toc, pager, breadcrumbs, edit URL, noindex.
    pub meta: serde_json::Value,
}

impl Page {
    /// A page from the bytes of its two files (`pages/<path>.html` and `pages/<path>.json`).
    ///
    /// # Errors
    /// What is wrong with the content, as text: a body that is not UTF-8 or metadata that is not JSON.
    pub fn from_bytes(html: Vec<u8>, meta: &[u8]) -> Result<Self, String> {
        let html = String::from_utf8(html).map_err(|e| format!("the body is not UTF-8: {e}"))?;
        let meta =
            serde_json::from_slice(meta).map_err(|e| format!("the metadata is not JSON: {e}"))?;
        Ok(Self { html, meta })
    }
}

/// What a path below a version root is.
#[derive(Debug, Clone)]
pub enum Lookup {
    /// A page of the bundle.
    Page(Box<Page>),
    /// An old path of this version: redirect to the page at this path.
    Redirect(String),
    /// Not in the bundle.
    Missing,
}

/// What Vyasa keeps in memory for one unpacked bundle.
#[derive(Debug)]
pub struct Index {
    /// The manifest's header (its page and file lists are the sets below, not kept).
    pub manifest: Header,
    pages: HashSet<String>,
    assets: HashSet<String>,
    redirects: BTreeMap<String, String>,
    scopes: Vec<Scope>,
}

/// A top-level section of a version (`nav/index.json`): its sidebar is `nav/<path>.html`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Scope {
    /// The top-level page's path, a single segment (`guides`).
    #[serde(rename = "scope")]
    pub path: String,
    /// Its title.
    pub title: String,
    /// Its URL.
    pub url: String,
}

#[derive(serde::Deserialize)]
struct NavIndex {
    scopes: Vec<Scope>,
}

impl Index {
    /// Whether the bundle has a page at `path` (below the version root; empty for the root).
    #[must_use]
    pub fn has_page(&self, path: &str) -> bool {
        self.pages.contains(path)
    }

    /// Whether the bundle has the asset `name` (`<sha256>.<ext>`, the file `assets/<name>`).
    #[must_use]
    pub fn has_asset(&self, name: &str) -> bool {
        self.assets.contains(name)
    }

    /// The page paths of the bundle, in no order.
    pub fn pages(&self) -> impl Iterator<Item = &str> {
        self.pages.iter().map(String::as_str)
    }

    /// The page an old path of this version redirects to.
    #[must_use]
    pub fn redirect(&self, path: &str) -> Option<&str> {
        self.redirects.get(path).map(String::as_str)
    }

    /// Every old path of this version with the path it leads to.
    pub fn redirects(&self) -> impl Iterator<Item = (&str, &str)> {
        self.redirects
            .iter()
            .map(|(from, to)| (from.as_str(), to.as_str()))
    }

    /// The version's top-level sections, in sidebar order.
    #[must_use]
    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }
}

/// The cache folder and the indexes of the bundles read so far.
#[derive(Debug)]
pub struct Cache {
    dir: PathBuf,
    indexes: Mutex<HashMap<String, Arc<Index>>>,
    /// The bundles found unpacked: a folder that is there stays for the life of the process (only the boot sweep
    /// removes one, and never one [`is_proven`] vouches for), so the hot path does not `stat` it again.
    unpacked: Mutex<HashSet<String>>,
}

fn io(what: &Path, e: &std::io::Error) -> AppError {
    AppError::internal_msg(format!("docs cache: {}: {e}", what.display()))
}

impl Cache {
    /// The cache at `dir` (created on the first unpack).
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            indexes: Mutex::new(HashMap::new()),
            unpacked: Mutex::new(HashSet::new()),
        }
    }

    /// The cache folder.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether `bundle_id` is unpacked here. The folder appears by one rename, so it is whole when it exists, and
    /// it must be durable or renamed in this boot ([`is_proven`]): after a crash an unmarked folder is not served.
    #[must_use]
    pub fn is_unpacked(&self, bundle_id: &str) -> bool {
        let known = |s: &Mutex<HashSet<String>>| {
            s.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(bundle_id)
        };
        if known(&self.unpacked) {
            return true;
        }
        let here = is_bundle_id(bundle_id)
            && self.dir.join(bundle_id).join("manifest.json").is_file()
            && is_proven(&self.dir, bundle_id, boot_id());
        if here {
            self.unpacked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(bundle_id.to_owned());
        }
        here
    }

    /// Forgets that `bundle_id` was found unpacked (and its index) when its folder is gone from disk, so the next
    /// [`Self::is_unpacked`] looks again. For the rare paths that must not trust the memo: a switch to a bundle,
    /// where a folder removed by hand would otherwise be served as missing pages.
    pub fn recheck(&self, bundle_id: &str) {
        if self.dir.join(bundle_id).join("manifest.json").is_file() {
            return;
        }
        self.unpacked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(bundle_id);
        self.lock().remove(bundle_id);
    }

    /// The index of an unpacked bundle, read on first use.
    ///
    /// # Errors
    /// Not found when the bundle is not unpacked; internal when its files cannot be read.
    pub fn index(&self, bundle_id: &str) -> Result<Arc<Index>, AppError> {
        if let Some(i) = self.lock().get(bundle_id) {
            return Ok(Arc::clone(i));
        }
        if !self.is_unpacked(bundle_id) {
            return Err(AppError::NotFound {
                resource: "docs bundle",
                ident: bundle_id.to_owned(),
            });
        }
        let root = self.dir.join(bundle_id);
        let (manifest, page_paths, file_paths) = read_listing(&read_manifest_file(&root)?)?;
        let path = root.join("redirects.json");
        let redirects = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| {
                AppError::internal_msg(format!("docs cache: {}: {e}", path.display()))
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(io(&path, &e)),
        };
        let path = root.join("nav/index.json");
        let scopes = match std::fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice::<NavIndex>(&b)
                    .map_err(|e| {
                        AppError::internal_msg(format!("docs cache: {}: {e}", path.display()))
                    })?
                    .scopes
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(io(&path, &e)),
        };
        let pages = page_paths.into_iter().collect();
        let assets = file_paths
            .iter()
            .filter_map(|f| f.strip_prefix("assets/"))
            .filter(|name| !name.contains('/'))
            .map(str::to_owned)
            .collect();
        let index = Arc::new(Index {
            manifest,
            pages,
            assets,
            redirects,
            scopes,
        });
        self.lock().insert(bundle_id.to_owned(), Arc::clone(&index));
        Ok(index)
    }

    /// Forgets the indexes of bundles not in `keep` (after a channel change).
    pub fn retain(&self, keep: &HashSet<&str>) {
        self.lock().retain(|id, _| keep.contains(id.as_str()));
    }

    /// Whether the page index of `bundle_id` is held.
    #[cfg(any(test, feature = "test-util"))]
    #[must_use]
    pub fn holds_index(&self, bundle_id: &str) -> bool {
        self.lock().contains_key(bundle_id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Index>>> {
        // A panic while holding the lock leaves the map whole (inserts and retains only).
        self.indexes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The file of the asset `name` of an unpacked bundle, when the manifest lists it.
    ///
    /// # Errors
    /// As [`Cache::index`].
    pub fn asset(&self, bundle_id: &str, name: &str) -> Result<Option<PathBuf>, AppError> {
        let index = self.index(bundle_id)?;
        Ok(index
            .has_asset(name)
            .then(|| self.dir.join(bundle_id).join("assets").join(name)))
    }

    /// The sidebar of the page at `path`, unmarked: its scope's prerendered `nav/<scope>.html`, or for a page in no
    /// scope (the version root, a hidden top-level page) the list of scopes in the same markup. Every link ends in
    /// `data-p="<path>">`, which [`super::chrome`] marks.
    ///
    /// # Errors
    /// As [`Cache::index`]; internal when a listed scope's file cannot be read.
    pub fn sidebar(&self, bundle_id: &str, path: &str) -> Result<String, AppError> {
        let index = self.index(bundle_id)?;
        let top = path.split('/').next().unwrap_or_default();
        if let Some(scope) = index
            .scopes
            .iter()
            .find(|s| !top.is_empty() && s.path == top)
        {
            if safe_segments(&scope.path).is_some() && !scope.path.contains('/') {
                let file = self
                    .dir
                    .join(bundle_id)
                    .join("nav")
                    .join(format!("{}.html", scope.path));
                return std::fs::read_to_string(&file).map_err(|e| io(&file, &e));
            }
        }
        let mut html = String::from("<nav class=\"vy-docs-nav\"><ul>");
        for s in &index.scopes {
            if super::chrome::site_path(&s.url).is_none() {
                continue;
            }
            let _ = write!(
                html,
                "<li><a href=\"{}\" data-p=\"{}\">{}</a></li>",
                super::chrome::escape(&s.url),
                super::chrome::escape(&s.path),
                super::chrome::escape(&s.title)
            );
        }
        html.push_str("</ul></nav>");
        Ok(html)
    }

    /// Looks `path` up in an unpacked bundle: `path` is below the version root, without leading or trailing `/`,
    /// empty for the root. An unsafe path is `Missing`, never a file outside the bundle.
    ///
    /// # Errors
    /// Not found when the bundle is not unpacked; internal when a listed page cannot be read.
    pub fn lookup(&self, bundle_id: &str, path: &str) -> Result<Lookup, AppError> {
        let index = self.index(bundle_id)?;
        if !index.has_page(path) {
            return Ok(index
                .redirects
                .get(path)
                .map_or(Lookup::Missing, |to| Lookup::Redirect(to.clone())));
        }
        let Some(stem) = page_stem(path) else {
            return Ok(Lookup::Missing);
        };
        let pages = self.dir.join(bundle_id).join("pages");
        let html_file = pages.join(format!("{stem}.html"));
        let meta_file = pages.join(format!("{stem}.json"));
        let html = std::fs::read(&html_file).map_err(|e| io(&html_file, &e))?;
        let meta = std::fs::read(&meta_file).map_err(|e| io(&meta_file, &e))?;
        let page = Page::from_bytes(html, &meta).map_err(|e| {
            AppError::internal_msg(format!("docs cache: {}: {e}", pages.join(stem).display()))
        })?;
        Ok(Lookup::Page(Box::new(page)))
    }

    /// Whether a search may offer the page at `path`: the bundle has it and its author did not mark it `noindex`.
    /// Metadata that is not JSON is logged and counts as no, since such a page cannot be served either.
    ///
    /// # Errors
    /// Not found when the bundle is not unpacked; internal when the metadata of a listed page cannot be read or its
    /// body is not there.
    pub fn offers_page(&self, bundle_id: &str, path: &str) -> Result<bool, AppError> {
        if !self.index(bundle_id)?.has_page(path) {
            return Ok(false);
        }
        let Some(stem) = page_stem(path) else {
            return Ok(false);
        };
        let pages = self.dir.join(bundle_id).join("pages");
        let body = pages.join(format!("{stem}.html"));
        std::fs::metadata(&body).map_err(|e| io(&body, &e))?;
        let file = pages.join(format!("{stem}.json"));
        let meta = std::fs::read(&file).map_err(|e| io(&file, &e))?;
        match serde_json::from_slice(&meta) {
            Ok(meta) => Ok(!super::chrome::is_noindex(&meta)),
            Err(error) => {
                tracing::warn!(%error, bundle_id, path, "a docs page with unreadable metadata is left out of the search");
                Ok(false)
            }
        }
    }
}

/// The file name, without its extension, of the page at `path` below `pages/`; `None` for an unsafe path.
fn page_stem(path: &str) -> Option<&str> {
    if path.is_empty() {
        return Some("_root");
    }
    safe_segments(path).map(|_| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_bundles::test_bundle::bundle;
    use crate::docs_bundles::unpack::unpack;

    fn cache_with(files: &[(&str, &str)]) -> (tempfile::TempDir, Cache, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (id, bytes) = bundle("0-3", files);
        unpack(bytes.as_slice(), dir.path(), Some(&id)).expect("unpacks");
        let cache = Cache::new(dir.path());
        (dir, cache, id)
    }

    #[test]
    fn a_search_is_offered_the_listed_pages_only() {
        let (dir, cache, id) = cache_with(&[
            ("pages/_root.html", "<p>root</p>"),
            ("pages/_root.json", r#"{"title":"Root"}"#),
            ("pages/a/hidden.html", "<p>hidden</p>"),
            (
                "pages/a/hidden.json",
                r#"{"title":"Hidden","noindex":true}"#,
            ),
            ("pages/a/open.html", "<p>open</p>"),
            ("pages/a/open.json", r#"{"title":"Open","noindex":false}"#),
        ]);
        let offers = |path| cache.offers_page(&id, path);
        assert!(offers("").expect("root"));
        assert!(offers("a/open").expect("open"));
        for path in ["a/hidden", "a/gone", "../a/open"] {
            assert!(!offers(path).expect(path), "{path}");
        }
        let file = dir.path().join(&id).join("pages/a/open.json");
        std::fs::remove_file(&file).expect("remove");
        assert!(offers("a/open").is_err(), "an unread page is not a no");
        std::fs::write(&file, "not json").expect("write");
        assert!(!offers("a/open").expect("not json"));
        std::fs::write(&file, r#"{"title":"Open"}"#).expect("write");
        assert!(offers("a/open").expect("whole again"));
        std::fs::remove_file(file.with_extension("html")).expect("remove");
        assert!(offers("a/open").is_err(), "a page without its body");
    }

    #[test]
    fn the_sidebar_is_the_scope_file_or_the_scope_list() {
        let (_d, cache, id) = cache_with(&[
            ("pages/_root.html", "<p>root</p>"),
            ("pages/_root.json", r#"{"title":"Root"}"#),
            ("pages/guides.html", "<p>g</p>"),
            ("pages/guides.json", r#"{"title":"Guides"}"#),
            ("nav/guides.html", "<nav>guides</nav>"),
            (
                "nav/index.json",
                r#"{"scopes":[{"scope":"guides","title":"G & co","url":"/docs/e/0-3/guides"},
                    {"scope":"js","title":"J","url":"javascript:alert(1)"},
                    {"scope":"host","title":"H","url":"//evil.example/"}]}"#,
            ),
        ]);
        assert_eq!(
            cache.sidebar(&id, "guides").expect("sidebar"),
            "<nav>guides</nav>"
        );
        assert_eq!(
            cache.sidebar(&id, "guides/deep/page").expect("sidebar"),
            "<nav>guides</nav>"
        );
        assert_eq!(
            cache.sidebar(&id, "").expect("sidebar"),
            "<nav class=\"vy-docs-nav\"><ul><li><a href=\"/docs/e/0-3/guides\" data-p=\"guides\">G &amp; co</a></li></ul></nav>",
            "the scopes whose url is not a path on this site are left out"
        );
        let (_d, bare, id) = cache_with(FILES);
        assert_eq!(
            bare.sidebar(&id, "guides/install").expect("no nav files"),
            "<nav class=\"vy-docs-nav\"><ul></ul></nav>"
        );
    }

    const FILES: &[(&str, &str)] = &[
        ("pages/_root.html", "<p>root</p>"),
        ("pages/_root.json", r#"{"title":"Root"}"#),
        ("pages/guides/install.html", "<p>install</p>"),
        ("pages/guides/install.json", r#"{"title":"Install"}"#),
        ("redirects.json", r#"{"setup":"guides/install"}"#),
        ("assets/ab12.png", "png"),
    ];

    #[test]
    fn a_folder_another_boot_left_unmarked_is_not_unpacked() {
        // Unpacked elsewhere and moved in: a whole folder with no marker, the record of a boot that is not this one.
        let (src, _c, id) = cache_with(FILES);
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::rename(src.path().join(&id), dir.path().join(&id)).expect("moves");
        std::fs::write(dir.path().join(format!("{id}.boot")), "boot-a").expect("record");
        let cache = Cache::new(dir.path());
        assert!(
            !cache.is_unpacked(&id),
            "after a crash an unmarked folder is not served"
        );
        // The refusal is not remembered: once marked durable the folder is unpacked.
        std::fs::write(dir.path().join(format!("{id}.unpacked")), "").expect("marker");
        assert!(cache.is_unpacked(&id));
    }

    #[test]
    fn finds_pages_and_redirects() {
        let (_d, cache, id) = cache_with(FILES);
        assert!(cache.is_unpacked(&id));
        let Lookup::Page(root) = cache.lookup(&id, "").expect("lookup") else {
            panic!("root is a page");
        };
        assert_eq!(root.html, "<p>root</p>");
        assert_eq!(root.meta["title"], "Root");
        let Lookup::Page(p) = cache.lookup(&id, "guides/install").expect("lookup") else {
            panic!("a page");
        };
        assert_eq!(p.meta["title"], "Install");
        assert!(
            matches!(cache.lookup(&id, "setup").expect("lookup"), Lookup::Redirect(to) if to == "guides/install")
        );
        for missing in ["nope", "guides", "../x", "_root", "guides/install.html"] {
            assert!(
                matches!(cache.lookup(&id, missing).expect("lookup"), Lookup::Missing),
                "{missing}"
            );
        }
        assert!(cache.index(&id).expect("index").has_page("guides/install"));
    }

    #[test]
    fn serves_only_listed_assets() {
        let (_d, cache, id) = cache_with(FILES);
        let path = cache
            .asset(&id, "ab12.png")
            .expect("index")
            .expect("listed");
        assert_eq!(std::fs::read(path).expect("read"), b"png");
        for missing in ["nope.png", "../manifest.json", "", "ab12.png/x"] {
            assert!(
                cache.asset(&id, missing).expect("index").is_none(),
                "{missing}"
            );
        }
    }

    #[test]
    fn a_bundle_without_redirects_has_none() {
        let (_d, cache, id) = cache_with(&FILES[..4]);
        assert!(matches!(
            cache.lookup(&id, "setup").expect("lookup"),
            Lookup::Missing
        ));
    }

    #[test]
    fn an_unknown_or_malformed_id_is_not_found() {
        let (_d, cache, _) = cache_with(FILES);
        assert!(!cache.is_unpacked("../etc"));
        assert!(!cache.is_unpacked(&"a".repeat(64)));
        assert!(matches!(
            cache.lookup(&"a".repeat(64), ""),
            Err(AppError::NotFound { .. })
        ));
    }

    #[test]
    fn retain_forgets_other_indexes() {
        let (_d, cache, id) = cache_with(FILES);
        cache.index(&id).expect("index");
        cache.retain(&HashSet::new());
        assert!(cache.lock().is_empty());
        // Read again on the next use.
        assert!(cache.index(&id).is_ok());
    }
}
