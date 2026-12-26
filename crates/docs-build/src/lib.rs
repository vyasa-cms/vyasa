//! `vyasa-docs-build`: builds a versioned docs bundle ([`FORMAT`]) from a docs folder at a git ref of a local
//! checkout. It never talks to GitHub or to a site.
//!
//! The pages are made by the importer itself: [`sync::run`] runs against an [`Env`] that answers its GitHub requests
//! with `git`, so paths, slugs, order, links and blocks are the ones the plugin would write. Only the plugin's own block
//! kinds are rewritten to core ones, so a site can serve the pages without the plugin.
//!
//! ```text
//! cargo run --release --manifest-path crates/docs-build/Cargo.toml -- --product engine --title 'Acme Engine' --repo DIR --folder docs --ref v0.3.0 \
//!     --version 0.3 --repo-url https://github.com/OWNER/NAME --latest 0.3 --latest-label '0.3 (latest)' --out OUT \
//!     [--link-products platform,sarathi]
//! ```
//!
//! Writes the version folder `OUT/PRODUCT/VERSION_SLUG/` (manifest, pages, nav, search corpus, assets, redirects; the
//! layout is in `docs/DOCS-BUNDLES.md`), packs it into `OUT/PRODUCT-VERSION_SLUG.tar.zst` and rewrites
//! `OUT/PRODUCT/versions.json`. The same source gives the same bytes: keys are sorted and nothing depends on the time or
//! the machine.

pub mod assets;
pub mod checks;
pub mod meta;
pub mod nav;
pub mod pack;
pub mod redirects;
pub mod render;
pub mod search;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use vyasa_docs::settings::Settings;
use vyasa_docs::sync::{self, Budget, Entry, Env, Managed, Put, Reply, BASE};

struct Local {
    dir: String,
    api: String,
    raw: String,
    kv: BTreeMap<String, String>,
    entries: Vec<Entry>,
    /// The commit's time: the importer's "today" (a page's last-updated date without one of its own), so the bundle
    /// does not depend on the day it is built.
    now_ms: u64,
}

fn git(dir: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let Some(v) = hex {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reply(body: String) -> Reply {
    Reply {
        status: 200,
        etag: None,
        body,
    }
}

impl Env for Local {
    fn get(&mut self, url: &str, _headers: &[(&str, String)]) -> Result<Reply, String> {
        if let Some(rest) = url.strip_prefix(&format!("{}/commits/", self.api)) {
            let rev = format!("{}^{{commit}}", percent_decode(rest));
            let sha = git(&self.dir, &["rev-parse", "--verify", &rev])?;
            return Ok(reply(String::from_utf8_lossy(&sha).trim().to_owned()));
        }
        if let Some(rest) = url.strip_prefix(&format!("{}/git/trees/", self.api)) {
            let (tree, recursive) = rest
                .strip_suffix("?recursive=1")
                .map_or((rest, false), |r| (r, true));
            let tree = percent_decode(tree);
            let mut args = vec!["ls-tree", "-l", "-z", "--full-tree"];
            if recursive {
                args.extend(["-r", "-t"]);
            }
            args.push(&tree);
            let out = git(&self.dir, &args)?;
            let items: Vec<Value> = String::from_utf8_lossy(&out)
                .split('\0')
                .filter_map(|line| {
                    let (meta, path) = line.split_once('\t')?;
                    let mut f = meta.split_whitespace();
                    let (_, kind, sha, size) = (f.next()?, f.next()?, f.next()?, f.next()?);
                    Some(json!({ "path": path, "type": kind, "sha": sha, "size": size.parse::<u64>().unwrap_or(0) }))
                })
                .collect();
            return Ok(reply(
                json!({ "sha": tree, "truncated": false, "tree": items }).to_string(),
            ));
        }
        if let Some(rest) = url.strip_prefix(&format!("{}/", self.raw)) {
            let (commit, path) = rest.split_once('/').ok_or("bad raw url")?;
            let spec = format!("{commit}:{}", percent_decode(path));
            let body = git(&self.dir, &["cat-file", "blob", &spec])?;
            return Ok(reply(String::from_utf8_lossy(&body).into_owned()));
        }
        Err(format!("unexpected url {url}"))
    }
    fn now_ms(&self) -> u64 {
        self.now_ms
    }
    fn kv_get(&mut self, key: &str) -> Result<Option<String>, String> {
        Ok(self.kv.get(key).cloned())
    }
    fn kv_set(&mut self, key: &str, value: &str) -> Result<(), String> {
        self.kv.insert(key.to_owned(), value.to_owned());
        Ok(())
    }
    fn kv_delete(&mut self, key: &str) -> Result<(), String> {
        self.kv.remove(key);
        Ok(())
    }
    fn kv_list(&mut self, prefix: &str) -> Result<Vec<String>, String> {
        Ok(self
            .kv
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
    fn put_entry(&mut self, entry: &Entry) -> Result<Put, String> {
        self.entries.push(entry.clone());
        Ok(Put::Created)
    }
    fn list_managed(&mut self) -> Result<Vec<Managed>, String> {
        Ok(Vec::new())
    }
    fn delete_entry(&mut self, _key: &str) -> Result<(), String> {
        Ok(())
    }
}

fn paragraph(text: &str) -> Value {
    json!({ "kind": "paragraph", "attrs": { "text": text }, "children": [] })
}

fn label(text: &str) -> Value {
    paragraph(&format!(
        "<strong>{}</strong>",
        vyasa_docs::blocks::esc(text)
    ))
}

fn code(code: &Value, language: &Value) -> Value {
    let language = language.as_str().filter(|l| !l.is_empty());
    json!({ "kind": "code", "attrs": { "code": code, "language": language }, "children": [] })
}

fn list_of<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Rewrites this plugin's block kinds to core ones, at every depth.
fn flatten(blocks: &[Value], out: &mut Vec<Value>) {
    for b in blocks {
        let attrs = &b["attrs"];
        match b["kind"].as_str().unwrap_or("") {
            "docs/tabs" => {
                for (i, pane) in list_of(b, "children").iter().enumerate() {
                    out.push(label(attrs["labels"][i].as_str().unwrap_or("Tab")));
                    flatten(list_of(pane, "children"), out);
                }
            }
            "docs/steps" => {
                for (i, step) in list_of(b, "children").iter().enumerate() {
                    out.push(label(&format!("Step {}", i + 1)));
                    flatten(list_of(step, "children"), out);
                }
            }
            "docs/params" => {
                let cell = |v: &Value| vyasa_docs::blocks::esc(v.as_str().unwrap_or(""));
                let rows: Vec<Value> = list_of(attrs, "rows")
                    .iter()
                    .map(|r| {
                        let required = if r["required"] == true { "yes" } else { "no" };
                        json!([
                            format!("<code>{}</code>", cell(&r["name"])),
                            cell(&r["type"]),
                            required,
                            cell(&r["default"]),
                            r["description"].as_str().unwrap_or(""),
                        ])
                    })
                    .collect();
                out.push(json!({ "kind": "table", "children": [], "attrs": {
                    "header": ["Name", "Type", "Required", "Default", "Description"], "rows": rows } }));
            }
            "docs/code-group" => {
                for tab in list_of(attrs, "tabs") {
                    out.push(label(tab["label"].as_str().unwrap_or("Code")));
                    out.push(code(&tab["code"], &tab["language"]));
                }
            }
            "docs/file-tree" => out.push(code(&attrs["tree"], &Value::Null)),
            _ => {
                let mut b = b.clone();
                let children = list_of(&b, "children").to_vec();
                let mut flat = Vec::new();
                flatten(&children, &mut flat);
                b["children"] = Value::Array(flat);
                out.push(b);
            }
        }
    }
}

/// The bundle's format name.
pub const FORMAT: &str = "vyasa-docs-bundle/2";

/// What to build.
#[derive(Debug, Clone)]
pub struct Options {
    /// The product, the first path segment below `/docs` (`engine`).
    pub product: String,
    /// The product's display name (`Acme Engine`): the root page, nav, manifest and sections line show
    /// `<title> <version>`.
    pub title: String,
    /// The local checkout the docs are read from.
    pub repo: String,
    /// The GitHub URL of that repository, for edit links.
    pub repo_url: String,
    /// The docs folder in the repository.
    pub folder: String,
    /// The git ref to build (a tag or a branch).
    pub git_ref: String,
    /// The docs version (`0.3`).
    pub version: String,
    /// The latest version of the product.
    pub latest: String,
    /// The switcher label of the latest version.
    pub latest_label: String,
    /// The output folder.
    pub out: PathBuf,
    /// Other products this version's pages may link to (`/docs/<product>/...`); its own product always may.
    pub link_products: Vec<String>,
}

/// Object keys in order, at every depth.
fn sorted(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let m: BTreeMap<String, Value> = m.into_iter().collect();
            Value::Object(
                m.into_iter()
                    .map(|(k, v)| (k, sorted(v)))
                    .collect::<Map<_, _>>(),
            )
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sorted).collect()),
        other => other,
    }
}

fn bytes_of(v: Value) -> Result<String, String> {
    serde_json::to_string_pretty(&sorted(v))
        .map(|s| s + "\n")
        .map_err(|e| e.to_string())
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    write_bytes(path, text.as_bytes())
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    std::fs::write(path, bytes).map_err(err)
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter()
        .fold(String::with_capacity(b.len() * 2), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

/// A page of the version being built.
struct Page {
    entry: Entry,
    /// Below the version root (`guides/install`); empty for the root itself.
    path: String,
    parent: Option<String>,
    hide: bool,
}

fn url(base: &str, path: &str) -> String {
    if path.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{path}")
    }
}

/// What the importer made of the docs at the commit.
struct Imported {
    commit: String,
    pages: Vec<Page>,
    warnings: Vec<String>,
    /// A page's edit link starts with this; the rest is its source path in the repository.
    edit_prefix: String,
    /// An image in the repository is linked at this address plus its path.
    raw_prefix: String,
}

/// Runs the importer against the checkout and orders its entries into pages, the root first.
fn import(o: &Options) -> Result<Imported, String> {
    let commit = git(
        &o.repo,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}", o.git_ref),
        ],
    )?;
    let commit = String::from_utf8_lossy(&commit).trim().to_owned();
    let committed = git(&o.repo, &["show", "-s", "--format=%ct", &commit])?;
    let committed: u64 = String::from_utf8_lossy(&committed)
        .trim()
        .parse()
        .map_err(|e| format!("commit time of {commit}: {e}"))?;
    let settings = Settings::from_json(
        &json!({ "repo_url": o.repo_url, "branch": o.git_ref, "folder": "", "latest_version": o.latest,
                 "sections": format!("{}/{} = {} {} | {} @ {}", o.product, o.version, o.title, o.version, o.folder, o.git_ref) })
        .to_string(),
    );
    let cfg = settings.sync_config()?;
    let slug = format!("{}/{}", cfg.repo.owner, cfg.repo.name);
    let mut env = Local {
        dir: o.repo.clone(),
        api: format!("https://api.github.com/repos/{slug}"),
        raw: format!("https://raw.githubusercontent.com/{slug}"),
        kv: BTreeMap::new(),
        entries: Vec::new(),
        now_ms: committed.saturating_mul(1000),
    };
    let budget = Budget {
        deadline_ms: u64::MAX,
        max_requests: u32::MAX,
        max_writes: u32::MAX,
    };
    let report = sync::run(&mut env, &cfg, None, budget)?;
    if !report.finished {
        return Err(format!("the import did not finish: {report:?}"));
    }
    let warnings = report.warnings.clone();

    // The importer also makes the product's own root: a site builds that one from versions.json.
    let root_key = format!("@section/{}/{}", o.product, o.version);
    let mut paths: BTreeMap<String, String> = BTreeMap::new();
    let mut pages: Vec<Page> = Vec::new();
    for entry in env.entries {
        let fields: Value = serde_json::from_str(&entry.fields_json).unwrap_or_default();
        let (path, parent, hide) = if entry.key == root_key {
            (String::new(), None, false)
        } else {
            let Some(parent_key) = entry.parent_key.as_deref() else {
                continue;
            };
            let parent = paths
                .get(parent_key)
                .ok_or(format!(
                    "{}: parent {parent_key} does not come first",
                    entry.key
                ))?
                .clone();
            let path = if parent.is_empty() {
                entry.slug.clone()
            } else {
                format!("{parent}/{}", entry.slug)
            };
            (path, Some(parent), fields["hide_from_nav"] == true)
        };
        paths.insert(entry.key.clone(), path.clone());
        pages.push(Page {
            entry,
            path,
            parent,
            hide,
        });
    }
    if pages.first().is_none_or(|p| !p.path.is_empty()) {
        return Err(format!("no pages under {} at {}", o.folder, o.git_ref));
    }
    let edit_prefix = vyasa_docs::github::edit_url(&cfg.repo, &o.git_ref, "");
    let raw_prefix = vyasa_docs::github::raw_base(&cfg.repo, &commit);
    Ok(Imported {
        commit,
        pages,
        warnings,
        edit_prefix,
        raw_prefix,
    })
}

/// The title a page shows: the root's is the product's with its version.
fn title_of(o: &Options, p: &Page) -> String {
    if p.path.is_empty() {
        format!("{} {}", o.title, o.version)
    } else {
        p.entry.title.clone()
    }
}

/// The pages as meta sees them.
fn meta_nodes(o: &Options, pages: &[Page], base: &str) -> Vec<meta::Node> {
    pages
        .iter()
        .map(|p| {
            let fields: Value = serde_json::from_str(&p.entry.fields_json).unwrap_or_default();
            meta::Node {
                path: p.path.clone(),
                parent: p.parent.clone(),
                title: title_of(o, p),
                url: url(base, &p.path),
                order: p.entry.position,
                hide: p.hide,
                cards: fields["cards"] == true,
            }
        })
        .collect()
}

/// Writes a page's source file at the commit to `to` and returns its path in the repository. The path is read back
/// from the page's edit link; a generated page has none, and no source.
fn write_source(
    o: &Options,
    commit: &str,
    edit_prefix: &str,
    entry: &Entry,
    to: &Path,
) -> Result<Option<(String, String)>, String> {
    let Some(source) = entry
        .edit_url
        .strip_prefix(edit_prefix)
        .filter(|s| !s.is_empty())
        .map(percent_decode)
    else {
        return Ok(None);
    };
    let md = git(
        &o.repo,
        &["cat-file", "blob", &format!("{commit}:{source}")],
    )?;
    let md = String::from_utf8(md).map_err(|e| format!("{source}: {e}"))?;
    write(to, &md)?;
    Ok(Some((source, md)))
}

/// Builds one version's bundle and rewrites the product's `versions.json`. Returns the number of pages.
///
/// # Errors
/// A git, import or file error.
pub fn build(o: &Options) -> Result<usize, String> {
    let Imported {
        commit,
        pages,
        warnings,
        edit_prefix,
        raw_prefix,
    } = import(o)?;
    let version_slug = o.version.replace('.', "-");
    let base = format!("/{BASE}/{}/{version_slug}", o.product);
    checks::paths(pages.iter().map(|p| p.path.as_str()))?;
    let page_paths: BTreeSet<String> = pages.iter().map(|p| p.path.clone()).collect();
    let mut products: BTreeSet<String> = o.link_products.iter().cloned().collect();
    products.insert(o.product.clone());
    let links = checks::Links {
        base: &base,
        pages: &page_paths,
        products: &products,
    };
    let mut broken = Vec::new();
    let mut unsanitized = Vec::new();

    let dir = fresh_dir(o.out.join(&o.product).join(&version_slug))?;
    let nodes = meta_nodes(o, &pages, &base);
    let index = meta::Index::new(&nodes);
    let mut listed = Vec::new();
    let mut docs = Vec::new();
    let mut moved = Vec::new();
    let mut assets = assets::Assets::default();
    let mut read = |path: &str| git(&o.repo, &["cat-file", "blob", &format!("{commit}:{path}")]);
    for p in &pages {
        let (mut flat, fields) = page_blocks(p)?;
        assets
            .rewrite(&mut flat, &raw_prefix, &base, &mut read)
            .map_err(|e| format!("{}: {e}", url(&base, &p.path)))?;
        let seo: Value = serde_json::from_str(&p.entry.seo_json).unwrap_or_default();
        let title = title_of(o, p);
        let rendered = render::render(&flat).map_err(|e| format!("{}: {e}", p.entry.key))?;
        let stem = if p.path.is_empty() { "_root" } else { &p.path };
        let source = write_source(
            o,
            &commit,
            &edit_prefix,
            &p.entry,
            &dir.join(format!("pages/{stem}.md")),
        )?;
        let source = source.map(|(path, md)| {
            moved.push((p.path.as_str(), redirects::from_source(&md)));
            path
        });
        let edit_url = (!p.entry.edit_url.is_empty()).then_some(&p.entry.edit_url);
        // The root is "hidden" to the importer's sidebar, not to search engines.
        let noindex = seo["noindex"] == true;
        let body = bytes_of(json!({
            "path": p.path, "url": url(&base, &p.path), "parent": p.parent, "slug": p.entry.slug,
            "title": title, "excerpt": p.entry.excerpt, "order": p.entry.position, "hidden": p.hide,
            "noindex": noindex, "content": { "schema_version": 1, "blocks": flat },
            "toc": rendered.toc, "breadcrumbs": index.breadcrumbs(&p.path),
            "pager": index.pager(&p.path), "edit_url": edit_url, "source": source,
            "last_updated": fields.get("last_updated"),
        }))?;
        let file = format!("pages/{stem}.json");
        listed.push(json!({
            "path": p.path, "url": url(&base, &p.path), "title": title, "parent": p.parent,
            "order": p.entry.position, "file": file, "sha256": hex(&Sha256::digest(body.as_bytes())),
        }));
        write(&dir.join(&file), &body)?;
        let html = vyasa_themes::sanitize_docs_html(&rendered.html);
        write(&dir.join(format!("pages/{stem}.html")), &html)?;
        broken.extend(links.check(&url(&base, &p.path), &html).err());
        unsanitized.extend(checks::sanitized(&format!("pages/{stem}.html"), &html).err());
        docs.push(search::Doc::new(
            &p.path,
            &url(&base, &p.path),
            &title,
            &html,
            &rendered.toc,
        ));
    }
    refuse("broken links", &broken)?;
    refuse("HTML the site would refuse", &unsanitized)?;
    for (name, bytes) in &assets.files {
        write_bytes(&dir.join(format!("assets/{name}")), bytes)?;
    }
    write_search_and_redirects(&dir, &base, &page_paths, docs, moved)?;
    write_nav(o, &dir, &base, &index)?;
    finish(
        o,
        &Built {
            dir: &dir,
            base: &base,
            version_slug: &version_slug,
            commit: &commit,
            listed,
            warnings,
            pages: &pages,
        },
    )?;
    write_versions(o)?;
    Ok(pages.len())
}

/// An error listing `problems` under `what`, if there are any.
fn refuse(what: &str, problems: &[String]) -> Result<(), String> {
    if problems.is_empty() {
        return Ok(());
    }
    Err(format!("{what}:\n{}", problems.join("\n")))
}

/// `dir`, emptied: a rebuild never keeps a file the new build did not write.
fn fresh_dir(dir: PathBuf) -> Result<PathBuf, String> {
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    Ok(dir)
}

/// A page's flattened blocks and its fields.
fn page_blocks(p: &Page) -> Result<(Vec<Value>, Value), String> {
    let blocks: Value =
        serde_json::from_str(&p.entry.blocks_json).map_err(|x| format!("{}: {x}", p.entry.key))?;
    let mut flat = Vec::new();
    flatten(blocks.as_array().map_or(&[], Vec::as_slice), &mut flat);
    // A root without an overview page only has cards of its children: nav.json says the same.
    let fields: Value = serde_json::from_str(&p.entry.fields_json).unwrap_or_default();
    if p.path.is_empty() && fields["cards"] == true {
        flat.clear();
    }
    Ok((flat, fields))
}

/// Writes `search/docs.jsonl` (one document per page, checked) and `redirects.json`.
fn write_search_and_redirects(
    dir: &Path,
    base: &str,
    pages: &BTreeSet<String>,
    docs: Vec<search::Doc>,
    moved: Vec<(&str, Vec<String>)>,
) -> Result<(), String> {
    let search = search::corpus(docs)?;
    // Page paths are unique (checked first), so the set holds one path per page.
    checks::search_count(search.lines().count(), pages.len())?;
    write(&dir.join("search/docs.jsonl"), &search)?;
    let redirects = redirects::collect(base, pages, moved)?;
    write(&dir.join("redirects.json"), &bytes_of(json!(redirects))?)
}

/// Writes `nav.json`, one `nav/<scope>.{json,html}` per scope and `nav/index.json`.
fn write_nav(o: &Options, dir: &Path, base: &str, index: &meta::Index<'_>) -> Result<(), String> {
    let nodes_tree = nav::tree(index, "");
    write(
        &dir.join("nav.json"),
        &bytes_of(
            json!({ "url": base, "title": format!("{} {}", o.title, o.version), "children": nodes_tree }),
        )?,
    )?;
    let (scopes, scope_list) = nav::scopes(index);
    for scope in scopes {
        write(
            &dir.join(format!("nav/{}.json", scope.path)),
            &bytes_of(scope.json)?,
        )?;
        let file = format!("nav/{}.html", scope.path);
        let html = vyasa_themes::sanitize_docs_html(&scope.html);
        checks::sanitized(&file, &html)?;
        write(&dir.join(&file), &html)?;
    }
    write(&dir.join("nav/index.json"), &bytes_of(scope_list)?)?;
    Ok(())
}

/// What `finish` writes the manifest from.
struct Built<'a> {
    dir: &'a Path,
    base: &'a str,
    version_slug: &'a str,
    commit: &'a str,
    listed: Vec<Value>,
    warnings: Vec<String>,
    pages: &'a [Page],
}

/// Checks the sizes, writes `manifest.json` (every other file with its sha256 and size, then the `bundle_id`) and
/// packs the folder into `OUT/PRODUCT-VERSION_SLUG.tar.zst`.
fn finish(o: &Options, b: &Built<'_>) -> Result<(), String> {
    let files = pack::files(b.dir)?;
    let bytes: u64 = files.iter().map(|f| f.bytes.len() as u64).sum();
    let nav_links = b
        .pages
        .iter()
        .filter(|p| !p.hide && !p.path.is_empty())
        .count();
    checks::sizes(files.len() + 1, bytes, nav_links)?;
    let mut warnings = b.warnings.clone();
    warnings.sort();
    let listed: Vec<Value> = files
        .iter()
        .map(|f| json!({ "path": f.path, "sha256": pack::sha256(&f.bytes), "size": f.bytes.len() }))
        .collect();
    let tool = format!("vyasa-docs-build {}", env!("CARGO_PKG_VERSION"));
    // Pages stay in the importer's order: every parent before its children.
    let mut manifest = json!({
        "format": FORMAT, "bundle_id": "", "product": o.product, "title": o.title, "version": o.version,
        // The label is the plain version: a bundle is a function of its ref and never knows it is the latest
        // (`versions.json` and the site's channel table carry the switcher label).
        "version_slug": b.version_slug, "label": o.version, "url": b.base,
        "source": { "repo": o.repo_url, "folder": o.folder, "ref": o.git_ref, "commit": b.commit },
        // The renderer is vyasa-themes of the same Vyasa commit as the builder.
        "tool": tool, "renderer": tool, "page_count": b.listed.len(), "total_bytes": bytes,
        "pages": b.listed, "files": listed, "warnings": warnings,
    });
    let id = pack::sha256(bytes_of(manifest.clone())?.as_bytes());
    manifest["bundle_id"] = json!(id);
    let manifest = bytes_of(manifest)?;
    write(&b.dir.join("manifest.json"), &manifest)?;
    let root = format!("{}/{}", o.product, b.version_slug);
    let to = o
        .out
        .join(format!("{}-{}.tar.zst", o.product, b.version_slug));
    pack::pack(&root, &files, manifest.as_bytes(), &to)
}

/// `versions.json`: every version present in the product's folder, the latest first, then newest first.
fn write_versions(o: &Options) -> Result<(), String> {
    let dir = o.out.join(&o.product);
    let mut found: Vec<(String, String)> = Vec::new();
    for item in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let manifest = item
            .map_err(|e| e.to_string())?
            .path()
            .join("manifest.json");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let m: Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", manifest.display()))?;
        if let (Some(v), Some(s)) = (m["version"].as_str(), m["version_slug"].as_str()) {
            found.push((v.to_owned(), s.to_owned()));
        }
    }
    let number = |v: &str| {
        v.split('.')
            .map(|n| n.parse().unwrap_or(0))
            .collect::<Vec<u64>>()
    };
    found.sort_by_key(|(v, _)| std::cmp::Reverse((*v == o.latest, number(v))));
    let versions: Vec<Value> = found
        .iter()
        .map(|(v, s)| {
            let latest = *v == o.latest;
            json!({ "version": v, "slug": s, "latest": latest, "label": if latest { &o.latest_label } else { v } })
        })
        .collect();
    write(
        &dir.join("versions.json"),
        &bytes_of(json!({ "product": o.product, "versions": versions }))?,
    )
}

/// Reads the command line.
///
/// # Errors
/// A missing, unknown or valueless argument.
pub fn options(args: &[String]) -> Result<Options, String> {
    let mut given: BTreeMap<&str, &str> = BTreeMap::new();
    for pair in args.chunks(2) {
        let [name, value] = pair else {
            return Err(format!("{} has no value", pair[0]));
        };
        let name = name
            .strip_prefix("--")
            .ok_or(format!("unexpected argument {name}"))?;
        given.insert(name, value);
    }
    let mut take = |name: &str| {
        given
            .remove(name)
            .map(str::to_owned)
            .ok_or(format!("--{name} is required"))
    };
    let o = Options {
        product: take("product")?,
        title: take("title")?,
        repo: take("repo")?,
        repo_url: take("repo-url")?,
        folder: take("folder")?,
        git_ref: take("ref")?,
        version: take("version")?,
        latest: take("latest")?,
        latest_label: take("latest-label")?,
        out: PathBuf::from(take("out")?),
        link_products: given
            .remove("link-products")
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    };
    if let Some(extra) = given.keys().next() {
        return Err(format!("unknown argument --{extra}"));
    }
    // Product and version name a folder under --out that the build deletes first, and latest must be a
    // version name: no empty name, no `..`, no separator.
    for (name, value) in [
        ("product", &o.product),
        ("version", &o.version),
        ("latest", &o.latest),
    ] {
        if !is_name(value) {
            return Err(format!("--{name} {value:?}: use [a-z0-9][a-z0-9.-]*"));
        }
    }
    Ok(o)
}

/// `[a-z0-9][a-z0-9.-]*` and no `..`.
fn is_name(v: &str) -> bool {
    v.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
        && !v.contains("..")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(product: &str, version: &str) -> Vec<String> {
        [
            "--product",
            product,
            "--title",
            "T",
            "--repo",
            "r",
            "--repo-url",
            "u",
            "--folder",
            "docs",
            "--ref",
            "v1",
            "--version",
            version,
            "--latest",
            "1.2",
            "--latest-label",
            "1.2 (latest)",
            "--out",
            "o",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    #[test]
    fn product_and_version_must_be_plain_names() {
        assert!(options(&args("engine", "1.2")).is_ok());
        assert!(options(&args("engine", "next")).is_ok());
        for (product, version) in [
            ("engine", ""),
            ("engine", ".."),
            ("engine", "1/2"),
            ("..", "1.2"),
            ("", "1.2"),
            ("Engine", "1.2"),
            ("engine", "-1"),
            ("engine", "1..2"),
        ] {
            let err = options(&args(product, version)).err().unwrap_or_default();
            assert!(
                err.contains("[a-z0-9][a-z0-9.-]*"),
                "{product:?} {version:?}: {err}"
            );
        }
    }
}
