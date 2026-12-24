//! Docs bundles at the design's size target (spec section 8): a generated bundle of about 30,000 pages (10 KB body
//! each, ~300 MB of pages) is imported (unpacked, checked, its search index built), then every page is served the way
//! the `/docs` route serves it (lookup, sidebar, chrome), twice, and the version search answers 1,000 queries.
//!
//! Asserted: the unpack of the bundle < 10 s; import (unpack + index) < 2 min; page server time p99 < 20 ms on the
//! first pass (the bundle's index read on first use; page bodies just written, so the OS page cache is warm: a node
//! that cannot drop caches without root measures Vyasa's side only) and < 2 ms on the second; search p99 < 50 ms;
//! every sidebar <= 1,500 links / 150 KB. Memory (Linux, `RssAnon`): serving runs in a fresh process (the test runs
//! its own binary again), as a node does after a restart, and its growth from before opening the bundle to after
//! every page was served and searched is < 15 MiB for the bundle and < 0.5 MiB per 1,000 pages. The import's own
//! memory (the index writer's fixed buffer) is reported, not bounded.
//!
//! The bounds are release-build bounds: the test is ignored in the debug `cargo test` run, and CI runs it alone:
//! `cargo test --release -p vyasa-search --test docs_bundles_scale -- --ignored --nocapture`.
//! `VYASA_SCALE_PAGES` sets a smaller size for a quick local run: the time bounds and the total memory bound still
//! apply, the per-1,000-pages bound only from 30,000 pages (serving holds about 11 MiB whatever the size, the search
//! reader and the allocator's arenas, so a small bundle cannot meet a rate set for the design size).
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::cast_precision_loss)]

use std::fmt::Write as _;
use std::io::{BufWriter, Write as _};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vyasa_core::docs_bundles::manifest::{bundle_id_of, FORMAT};
use vyasa_core::docs_bundles::unpack::unpack;
use vyasa_core::docs_bundles::{chrome, Cache, Channel, Context, Lookup};
use vyasa_search::docs::{index_dir, DocsIndex};

const SCOPES: usize = 10;
const GROUPS: usize = 30;
const BODY_BYTES: usize = 10 * 1024;
const CORPUS_BODY_BYTES: usize = 5 * 1024;
const MAX_SIDEBAR_LINKS: usize = 1_500;
const MAX_SIDEBAR_BYTES: usize = 150 * 1024;
const QUERIES: usize = 1_000;
const MIB: f64 = 1024.0 * 1024.0;

/// A small deterministic generator (an LCG), so every run builds the same bundle.
struct Words {
    state: u64,
    vocab: Vec<String>,
}

impl Words {
    fn new() -> Self {
        const SYL: [&str; 24] = [
            "ka", "ri", "shu", "vo", "len", "tar", "mi", "do", "pra", "gen", "lo", "sat", "ne",
            "qu", "ber", "zo", "fi", "har", "ul", "ex", "mon", "ti", "rak", "es",
        ];
        let mut w = Self {
            state: 0x9e37_79b9_7f4a_7c15,
            vocab: Vec::new(),
        };
        for _ in 0..2_000 {
            let n = 2 + w.below(3);
            let word: String = (0..n).map(|_| SYL[w.below(SYL.len())]).collect();
            w.vocab.push(word);
        }
        w
    }

    fn below(&mut self, n: usize) -> usize {
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from((self.state >> 33) % (n as u64)).unwrap()
    }

    fn word(&mut self) -> &str {
        let i = self.below(self.vocab.len());
        &self.vocab[i]
    }

    /// Text of about `bytes` bytes.
    fn text(&mut self, bytes: usize) -> String {
        let mut s = String::with_capacity(bytes + 16);
        while s.len() < bytes {
            let w = self.word().to_owned();
            s.push_str(&w);
            s.push(' ');
        }
        s
    }
}

/// The page paths below the version root: the root, then per scope its page, its groups and their pages.
fn page_paths(pages: usize) -> Vec<String> {
    let per_group = pages
        .saturating_sub(1 + SCOPES + SCOPES * GROUPS)
        .div_ceil(SCOPES * GROUPS)
        .max(1);
    let mut out = vec![String::new()];
    for s in 0..SCOPES {
        out.push(format!("s{s}"));
        for g in 0..GROUPS {
            out.push(format!("s{s}/g{g}"));
            for p in 0..per_group {
                out.push(format!("s{s}/g{g}/p{p}"));
            }
        }
    }
    out
}

fn url(path: &str) -> String {
    vyasa_core::docs_bundles::chrome::address("engine", "0-3", path)
}

fn stem(path: &str) -> &str {
    if path.is_empty() {
        "_root"
    } else {
        path
    }
}

/// A scope's sidebar: every group, and the pages of as many groups as fit under the link limit.
fn sidebar(groups: &[(String, Vec<String>)]) -> String {
    let mut html = String::from("<nav class=\"vy-docs-nav\"><ul>");
    let mut links = groups.len();
    for (g, children) in groups {
        let expand = links + children.len() <= MAX_SIDEBAR_LINKS - 10;
        let _ = write!(html, "<li><a href=\"{}\" data-p=\"{g}\">{g}</a>", url(g));
        if expand {
            links += children.len();
            html.push_str("<ul>");
            for c in children {
                let _ = write!(
                    html,
                    "<li><a href=\"{}\" data-p=\"{c}\">Page {c}</a></li>",
                    url(c)
                );
            }
            html.push_str("</ul>");
        }
        html.push_str("</li>");
    }
    html.push_str("</ul></nav>");
    html
}

/// A bundle archive being written: every file but the manifest is listed in it.
struct Archive {
    tar: tar::Builder<zstd::Encoder<'static, BufWriter<std::fs::File>>>,
    listed: Vec<Value>,
    total: u64,
}

impl Archive {
    fn create(out: &Path) -> Self {
        let file = std::fs::File::create(out).expect("create");
        let enc = zstd::Encoder::new(BufWriter::new(file), 3).expect("zstd");
        Self {
            tar: tar::Builder::new(enc),
            listed: Vec::new(),
            total: 0,
        }
    }

    fn append(&mut self, rel: &str, bytes: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(0);
        self.tar
            .append_data(&mut h, format!("engine/0-3/{rel}"), bytes)
            .expect("append");
    }

    fn add(&mut self, rel: &str, bytes: &[u8]) {
        self.append(rel, bytes);
        self.listed.push(
            json!({"path": rel, "size": bytes.len(), "sha256": hex::encode(Sha256::digest(bytes))}),
        );
        self.total += bytes.len() as u64;
    }

    /// Writes the manifest and closes the archive; returns the bundle's id and its unpacked size.
    fn finish(mut self, paths: &[String]) -> (String, u64) {
        let pages: Vec<Value> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| json!({"path": p, "title": format!("Page {i}")}))
            .collect();
        let listed = std::mem::take(&mut self.listed);
        let mut m = json!({
            "format": FORMAT, "bundle_id": "", "product": "engine", "version": "0.3", "version_slug": "0-3",
            "label": "0.3", "source": {"repo": "r", "ref": "v0.3.0", "commit": "c"},
            "page_count": pages.len(), "total_bytes": self.total, "pages": pages, "files": listed,
        });
        let id = bundle_id_of(&m).expect("id");
        m["bundle_id"] = json!(id);
        let manifest = serde_json::to_vec_pretty(&m).expect("json");
        drop(m);
        self.append("manifest.json", &manifest);
        let enc = self.tar.into_inner().expect("tar");
        enc.finish().expect("zstd").flush().expect("flush");
        (id, self.total)
    }
}

/// Adds every page (body, metadata) and the search corpus.
fn add_pages(archive: &mut Archive, paths: &[String]) {
    let mut words = Words::new();
    let mut corpus = String::new();
    for (i, path) in paths.iter().enumerate() {
        let title = format!("Page {} {}", i, words.word());
        let mut html = String::with_capacity(BODY_BYTES + 512);
        let mut toc = Vec::new();
        for h in 0..4 {
            let (a2, a3) = (format!("part-{h}"), format!("part-{h}-detail"));
            let _ = write!(
                html,
                "<h2 id=\"{a2}\">Part {h}</h2><p>{}</p><h3 id=\"{a3}\">Detail {h}</h3><p>{}</p>",
                words.text(BODY_BYTES / 8),
                words.text(BODY_BYTES / 8)
            );
            toc.push(json!({"level": 2, "anchor": a2, "text": format!("Part {h}")}));
            toc.push(json!({"level": 3, "anchor": a3, "text": format!("Detail {h}")}));
        }
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let crumbs: Vec<Value> = (1..segs.len())
            .map(|n| {
                let p = segs[..n].join("/");
                json!({"path": p, "url": url(&p), "title": p})
            })
            .collect();
        let near = |j: usize| json!({"url": url(&paths[j]), "title": format!("Page {j}")});
        let meta = json!({
            "title": title, "excerpt": words.text(150), "toc": toc, "breadcrumbs": crumbs,
            "pager": {"prev": i.checked_sub(1).map_or(Value::Null, near),
                      "next": if i + 1 < paths.len() { near(i + 1) } else { Value::Null }},
            "edit_url": format!("https://example.invalid/edit/{}.md", stem(path)),
        });
        archive.add(&format!("pages/{}.html", stem(path)), html.as_bytes());
        archive.add(
            &format!("pages/{}.json", stem(path)),
            &serde_json::to_vec(&meta).expect("json"),
        );
        let doc = json!({
            "id": path, "url": url(path), "title": title,
            "headings": ["Part 0", "Part 1", "Part 2", "Part 3"], "body": words.text(CORPUS_BODY_BYTES),
        });
        corpus.push_str(&doc.to_string());
        corpus.push('\n');
    }
    archive.add("search/docs.jsonl", corpus.as_bytes());
}

/// Adds the sidebars, the scope list and the redirects.
fn add_nav(archive: &mut Archive, paths: &[String]) {
    let mut scopes = Vec::new();
    for s in 0..SCOPES {
        let scope = format!("s{s}");
        let groups: Vec<(String, Vec<String>)> = (0..GROUPS)
            .map(|g| {
                let gp = format!("{scope}/g{g}");
                let prefix = format!("{gp}/");
                let children = paths
                    .iter()
                    .filter(|p| p.starts_with(&prefix))
                    .cloned()
                    .collect();
                (gp, children)
            })
            .collect();
        let html = sidebar(&groups);
        archive.add(&format!("nav/{scope}.html"), html.as_bytes());
        scopes.push(json!({"scope": scope, "title": format!("Scope {s}"), "url": url(&scope)}));
    }
    archive.add(
        "nav/index.json",
        &serde_json::to_vec(&json!({"scopes": scopes})).expect("json"),
    );
    let redirects: serde_json::Map<String, Value> = paths
        .iter()
        .step_by(30)
        .filter(|p| !p.is_empty())
        .map(|p| (format!("old/{p}"), Value::String(p.clone())))
        .collect();
    archive.add(
        "redirects.json",
        &serde_json::to_vec(&redirects).expect("json"),
    );
}

/// Writes the bundle as `tar.zst` to `out`, the manifest last; returns its id and its unpacked size.
fn write_bundle(out: &Path, paths: &[String]) -> (String, u64) {
    let mut archive = Archive::create(out);
    add_pages(&mut archive, paths);
    add_nav(&mut archive, paths);
    archive.finish(paths)
}

/// This process's anonymous resident memory in bytes (Linux); `None` elsewhere.
fn rss_anon() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("RssAnon:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

fn p99(times: &mut [Duration]) -> Duration {
    times.sort_unstable();
    times[(times.len() * 99 / 100).min(times.len() - 1)]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// One request's work on the `/docs` route after the channel lookup: the page, its sidebar and its chrome.
fn serve(cache: &Cache, id: &str, channels: &[Channel], path: &str) -> usize {
    let Lookup::Page(page) = cache.lookup(id, path).expect("lookup") else {
        panic!("{path:?} is not a page");
    };
    let side = cache.sidebar(id, path).expect("sidebar");
    let has_page = |b: &str, p: &str| cache.index(b).is_ok_and(|i| i.has_page(p));
    let c = chrome(&Context {
        product: "engine",
        channel: &channels[0],
        channels,
        path,
        page: &page,
        sidebar: &side,
        has_page: &has_page,
    });
    page.html.len() + c.sidebar.len() + c.toc.len() + c.pager.len()
}

const TEST: &str = "a_30000_page_bundle_imports_serves_and_searches_within_the_targets";

/// Set in the child process that serves an imported bundle: `<cache dir>\n<bundle id>\n<pages>`.
const SERVE_ENV: &str = "VYASA_SCALE_SERVE";

#[test]
#[ignore = "30,000-page scale test, release bounds: cargo test --release -p vyasa-search --test docs_bundles_scale -- --ignored"]
fn a_30000_page_bundle_imports_serves_and_searches_within_the_targets() {
    if let Ok(arg) = std::env::var(SERVE_ENV) {
        let mut parts = arg.lines();
        let (dir, id, pages) = (
            parts.next().expect("dir"),
            parts.next().expect("id"),
            parts.next().expect("pages").parse().expect("pages"),
        );
        serve_imported(Path::new(dir), id, pages);
        return;
    }
    let pages: usize = std::env::var("VYASA_SCALE_PAGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30_000);
    let work = tempfile::tempdir().expect("tempdir");
    let archive = work.path().join("bundle.tar.zst");
    let paths = page_paths(pages);
    let n = paths.len();
    let t = Instant::now();
    let (id, total) = write_bundle(&archive, &paths);
    drop(paths);
    let packed = std::fs::metadata(&archive).expect("archive").len();
    println!(
        "generated {n} pages: {:.0} MiB unpacked, {:.0} MiB tar.zst in {:.1} s",
        total as f64 / MIB,
        packed as f64 / MIB,
        t.elapsed().as_secs_f64()
    );

    // Import: unpack and check, then build the search index from the corpus.
    let cache_dir = work.path().join("docs-cache");
    let rss_before = rss_anon();
    let t = Instant::now();
    let manifest = unpack(
        std::fs::File::open(&archive).expect("open"),
        &cache_dir,
        Some(&id),
    )
    .expect("unpacks");
    let unpack_time = t.elapsed();
    assert_eq!(manifest.page_count, n as u64);
    drop(manifest);
    let corpus = cache_dir.join(&id).join("search/docs.jsonl");
    let cache = Cache::new(&cache_dir);
    let (built, documents) = DocsIndex::build(
        &corpus,
        &index_dir(&cache_dir.join(".search"), &id),
        &|path, _url| cache.offers_page(&id, path),
    )
    .expect("index");
    let import_time = t.elapsed();
    assert_eq!((built.doc_count(), documents), (n as u64, n as u64));
    drop(built);
    println!(
        "unpack {:.1} s, import {:.1} s",
        unpack_time.as_secs_f64(),
        import_time.as_secs_f64()
    );
    if let (Some(before), Some(after)) = (rss_before, rss_anon()) {
        // Reported, not bounded: the index writer's fixed buffer, which the allocator keeps for reuse.
        println!(
            "import: anonymous memory {:.1} MiB -> {:.1} MiB",
            before as f64 / MIB,
            after as f64 / MIB
        );
    }
    assert!(
        unpack_time < Duration::from_secs(10),
        "unpack {unpack_time:?}"
    );
    assert!(
        import_time < Duration::from_secs(120),
        "import {import_time:?}"
    );

    // Serve in a fresh process, as a node does after a restart, so the import's freed memory cannot hide what
    // serving holds.
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args([
            TEST,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(SERVE_ENV, format!("{}\n{id}\n{pages}", cache_dir.display()))
        .output()
        .expect("child");
    print!("{}", String::from_utf8_lossy(&out.stdout));
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "the serving process failed");
}

/// Serves every page of an imported bundle twice (the first pass reads the bundle's index on first use) and asks
/// the version search 1,000 queries, then checks the time, sidebar and memory bounds.
fn serve_imported(cache_dir: &Path, id: &str, pages: usize) {
    let paths = page_paths(pages);
    let n = paths.len();
    let mut first = Vec::with_capacity(n);
    let mut second = Vec::with_capacity(n);
    let mut search_times = Vec::with_capacity(QUERIES);
    let mut words = Words::new();
    let queries: Vec<String> = (0..QUERIES)
        .map(|i| match i % 3 {
            0 => format!("page {}", words.below(n)),
            1 => words.word().to_owned(),
            _ => {
                let a = words.word().to_owned();
                format!("{a} {}", words.word())
            }
        })
        .collect();
    drop(words);
    let channels = vec![Channel {
        slug: "0-3".to_owned(),
        label: "0.3".to_owned(),
        position: 0,
        latest: true,
        active_bundle: Some(id.to_owned()),
        frozen: false,
    }];
    let rss_before = rss_anon();

    let search = DocsIndex::open(&index_dir(&cache_dir.join(".search"), id)).expect("open");
    let cache = Cache::new(cache_dir);
    let mut served: usize = 0;
    for (pass, times) in [&mut first, &mut second].into_iter().enumerate() {
        for path in &paths {
            let t = Instant::now();
            served += serve(&cache, id, &channels, path);
            times.push(t.elapsed());
        }
        assert_eq!(times.len(), n, "pass {pass}");
    }
    for q in &queries {
        let t = Instant::now();
        let hits = search.search(q, 10).expect("search");
        search_times.push(t.elapsed());
        assert!(!hits.is_empty(), "no hit for {q:?}");
    }
    let rss_after = rss_anon();

    let index = cache.index(id).expect("index");
    for scope in index.scopes() {
        let side = cache.sidebar(id, &scope.path).expect("sidebar");
        let links = side.matches("data-p=").count();
        assert!(links <= MAX_SIDEBAR_LINKS, "{}: {links} links", scope.path);
        assert!(
            side.len() <= MAX_SIDEBAR_BYTES,
            "{}: {} bytes",
            scope.path,
            side.len()
        );
    }

    let (p1, p2, ps) = (p99(&mut first), p99(&mut second), p99(&mut search_times));
    println!(
        "page p99 {:.2} ms first pass, {:.2} ms second; search p99 {:.2} ms; {:.0} MiB served",
        ms(p1),
        ms(p2),
        ms(ps),
        served as f64 / MIB
    );
    if let (Some(before), Some(after)) = (rss_before, rss_after) {
        let grown = after.saturating_sub(before);
        let per_1000 = grown as f64 / (n as f64 / 1000.0);
        let index_files: u64 = walk_size(&index_dir(&cache_dir.join(".search"), id));
        println!(
            "serving: anonymous memory {:.1} MiB -> {:.1} MiB, {:.2} MiB for the bundle, {:.3} MiB per 1,000 \
             pages; search index files {:.1} MiB (mmapped, page cache)",
            before as f64 / MIB,
            after as f64 / MIB,
            grown as f64 / MIB,
            per_1000 / MIB,
            index_files as f64 / MIB
        );
        assert!(grown < 15 * 1024 * 1024, "{grown} bytes for one bundle");
        assert!(
            n < 30_000 || per_1000 < 0.5 * MIB,
            "{per_1000:.0} bytes per 1,000 pages"
        );
    }
    assert!(p1 < Duration::from_millis(20), "first pass p99 {p1:?}");
    assert!(p2 < Duration::from_millis(2), "second pass p99 {p2:?}");
    assert!(ps < Duration::from_millis(50), "search p99 {ps:?}");
}

fn walk_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |rd| {
        rd.filter_map(Result::ok)
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => walk_size(&e.path()),
                Ok(m) => m.len(),
                Err(_) => 0,
            })
            .sum()
    })
}
