//! `vyasa-docs-build`, built from a small git tree.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use vyasa_docs_build as tool;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .status()
        .expect("git runs")
        .success();
    assert!(ok, "git {args:?}");
}

fn files(dir: &Path, below: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    for item in std::fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        if path.is_dir() {
            files(&path, below, out);
        } else {
            let name = path
                .strip_prefix(below)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            out.insert(name, std::fs::read(&path).unwrap());
        }
    }
}

fn fixture(name: &str) -> (PathBuf, tool::Options) {
    let tmp = std::env::temp_dir().join(format!("docs-bundle-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    for (path, text) in [
        ("docs/index.md", "# Start here\n\nSee [install](guides/install.md).\n\n![Shot](guides/img/shot.PNG)\n"),
        (
            "docs/guides/install.md",
            "---\ntitle: Install\nredirect_from: [setup, /docs/engine/1-2/old/install]\n---\n\n<Tabs>\n<Tab title=\"pip\">\n\n```bash\npip install x\n```\n\n</Tab>\n</Tabs>\n\n```tree\na/\n```\n",
        ),
        ("docs/guides/secret.md", "---\ntitle: Secret\nhide: true\n---\n\n## Why \"hidden\"\n\nHidden.\n"),
        ("docs/guides/img/shot.PNG", "png bytes"),
    ] {
        let file = repo.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "docs"]);
    git(&repo, &["tag", "v1.2.0"]);
    let options = tool::Options {
        product: "engine".into(),
        title: "Acme Engine".into(),
        repo: repo.to_string_lossy().into_owned(),
        repo_url: "https://github.com/o/r".into(),
        folder: "docs".into(),
        git_ref: "v1.2.0".into(),
        version: "1.2".into(),
        latest: "1.2".into(),
        latest_label: "1.2 (latest)".into(),
        out: tmp.join("out"),
        link_products: Vec::new(),
    };
    (tmp, options)
}

fn read(path: PathBuf) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn the_same_source_gives_the_same_bytes() {
    let (tmp, options) = fixture("same");
    tool::build(&options).unwrap();
    let mut first = BTreeMap::new();
    files(&options.out, &options.out, &mut first);
    tool::build(&options).unwrap();
    let mut second = BTreeMap::new();
    files(&options.out, &options.out, &mut second);
    assert_eq!(first, second);
    std::fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn the_bundle_does_not_know_it_is_the_latest() {
    let (tmp, mut options) = fixture("latest");
    tool::build(&options).unwrap();
    let mut first = BTreeMap::new();
    files(&options.out.join("engine/1-2"), &options.out, &mut first);
    let first_packed = std::fs::read(options.out.join("engine-1-2.tar.zst")).unwrap();
    let manifest = read(options.out.join("engine/1-2/manifest.json"));
    assert_eq!(manifest["label"], "1.2");
    // A newer release came out: the same ref gives the same version folder; only versions.json changes.
    options.latest = "1.3".into();
    options.latest_label = "1.3 (latest)".into();
    tool::build(&options).unwrap();
    let mut second = BTreeMap::new();
    files(&options.out.join("engine/1-2"), &options.out, &mut second);
    assert_eq!(first, second);
    // The packed bundle is the artifact Vyasa imports by its sha256: it must not change either.
    let second_packed = std::fs::read(options.out.join("engine-1-2.tar.zst")).unwrap();
    assert!(
        second_packed.eq(&first_packed),
        "engine-1-2.tar.zst changed when a newer release came out"
    );
    assert_eq!(
        read(options.out.join("engine/versions.json"))["versions"],
        json!([{ "version": "1.2", "slug": "1-2", "latest": false, "label": "1.2" }])
    );
    std::fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn a_small_tree_gives_the_expected_bundle() {
    let (tmp, options) = fixture("golden");
    assert_eq!(tool::build(&options).unwrap(), 5);
    let dir = options.out.join("engine/1-2");
    let manifest = read(dir.join("manifest.json"));
    assert_eq!(manifest["format"], "vyasa-docs-bundle/2");
    assert_eq!(manifest["page_count"], 5);
    assert_eq!(manifest["title"], "Acme Engine");
    assert_eq!(manifest["source"]["commit"].as_str().unwrap().len(), 40);
    let paths: Vec<&str> = manifest["pages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        ["", "overview", "guides", "guides/install", "guides/secret"]
    );
    for page in manifest["pages"].as_array().unwrap() {
        use sha2::Digest;
        let body = std::fs::read(dir.join(page["file"].as_str().unwrap())).unwrap();
        let sum: String = sha2::Sha256::digest(&body)
            .iter()
            .fold(String::new(), |s, b| s + &format!("{b:02x}"));
        assert_eq!(page["sha256"], sum.as_str());
    }

    // The tree the sidebar shows: the hidden page is not in it.
    let leaf = |path: &str, title: &str, order: u32| json!({ "path": path, "title": title, "order": order, "url": format!("/docs/engine/1-2/{path}"), "children": [] });
    let mut guides = leaf("guides", "Guides", 20);
    guides["children"] = json!([leaf("guides/install", "Install", 10)]);
    assert_eq!(
        read(dir.join("nav.json"))["children"],
        json!([leaf("overview", "Start here", 10), guides])
    );

    // The product's display name, not its path segment, titles the root and the nav.
    assert_eq!(read(dir.join("nav.json"))["title"], "Acme Engine 1.2");
    assert_eq!(
        read(dir.join("pages/_root.json"))["title"],
        "Acme Engine 1.2"
    );

    // Links point at the bundle's own pages, and only core block kinds are left.
    let overview = read(dir.join("pages/overview.json"));
    assert_eq!(
        overview["content"]["blocks"][0]["attrs"]["text"],
        "See <a href=\"/docs/engine/1-2/guides/install\">install</a>."
    );
    let install = read(dir.join("pages/guides/install.json"));
    let kinds: Vec<&str> = install["content"]["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["paragraph", "code", "code"]);
    assert_eq!(
        install["content"]["blocks"][0]["attrs"]["text"],
        "<strong>pip</strong>"
    );
    // The body HTML, from Vyasa's own renderer: the flattened tab label and both code blocks.
    let html = std::fs::read_to_string(dir.join("pages/guides/install.html")).unwrap();
    assert!(html.contains("<strong>pip</strong>"), "{html}");
    assert_eq!(html.matches("<pre").count(), 2, "{html}");
    for path in ["_root", "overview", "guides", "guides/secret"] {
        assert!(dir.join(format!("pages/{path}.html")).is_file(), "{path}");
    }
    assert_eq!(read(dir.join("pages/guides/secret.json"))["noindex"], true);
    // Heading anchors keep the renderer's `vy-h-N` ids (the docs HTML policy), so the page's toc links resolve.
    let secret = read(dir.join("pages/guides/secret.json"));
    let anchor = secret["toc"][0]["anchor"].as_str().unwrap().to_owned();
    assert!(anchor.starts_with("#vy-h-"), "{anchor}");
    let html = std::fs::read_to_string(dir.join("pages/guides/secret.html")).unwrap();
    assert!(html.contains(&format!("id=\"{}\"", &anchor[1..])), "{html}");

    // Meta around the body, and the page's own source at the commit.
    assert_eq!(install["source"], "docs/guides/install.md");
    assert!(install["edit_url"]
        .as_str()
        .unwrap()
        .ends_with("/edit/v1.2.0/docs/guides/install.md"));
    let crumbs: Vec<&str> = install["breadcrumbs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(crumbs, ["", "guides"]);
    assert_eq!(install["pager"]["prev"]["path"], "guides");
    assert!(install["last_updated"].is_string());
    let md = std::fs::read_to_string(dir.join("pages/guides/install.md")).unwrap();
    assert!(
        md.starts_with("---\ntitle: Install\nredirect_from:"),
        "{md}"
    );
    assert_eq!(
        read(options.out.join("engine/versions.json"))["versions"],
        json!([{ "version": "1.2", "slug": "1-2", "latest": true, "label": "1.2 (latest)" }])
    );
    format_2_files(&options.out, &dir);
    std::fs::remove_dir_all(tmp).unwrap();
}

/// What `/2` adds: redirects, nav scopes, the search corpus, the file list, the bundle id and the packed bundle.
fn format_2_files(out: &Path, dir: &Path) {
    use sha2::Digest;

    assert_eq!(
        read(dir.join("redirects.json")),
        json!({ "old/install": "guides/install", "setup": "guides/install" })
    );
    let index = read(dir.join("nav/index.json"));
    let scopes: Vec<&str> = index["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["scope"].as_str().unwrap())
        .collect();
    assert_eq!(scopes, ["overview", "guides"]);
    assert_eq!(
        read(dir.join("nav/guides.json"))["children"][0]["path"],
        "guides/install"
    );
    let html = std::fs::read_to_string(dir.join("nav/guides.html")).unwrap();
    assert!(
        html.contains(
            // `data-p` stays the last attribute after the HTML policy: a site marks the current page by it.
            "<a href=\"/docs/engine/1-2/guides/install\" rel=\"noopener noreferrer\" data-p=\"guides/install\">Install</a>"
        ),
        "{html}"
    );
    assert!(!html.contains("secret"), "{html}");
    let corpus = std::fs::read_to_string(dir.join("search/docs.jsonl")).unwrap();
    let docs: Vec<Value> = corpus
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ids: Vec<&str> = docs.iter().map(|d| d["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        ["", "guides", "guides/install", "guides/secret", "overview"]
    );
    assert!(
        docs[2]["body"].as_str().unwrap().contains("pip install x"),
        "{corpus}"
    );

    let manifest = read(dir.join("manifest.json"));
    let mut on_disk = BTreeMap::new();
    files(dir, dir, &mut on_disk);
    on_disk.remove("manifest.json");
    let listed: BTreeMap<String, u64> = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_owned(),
                f["size"].as_u64().unwrap(),
            )
        })
        .collect();
    let sizes: BTreeMap<String, u64> = on_disk
        .iter()
        .map(|(k, v)| (k.clone(), v.len() as u64))
        .collect();
    assert_eq!(listed, sizes);
    // bundle_id is the sha256 of the manifest written with an empty id.
    let id = manifest["bundle_id"].as_str().unwrap().to_owned();
    let text = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
    let blank = text.replacen(&id, "", 1);
    let sum: String = sha2::Sha256::digest(blank.as_bytes())
        .iter()
        .fold(String::new(), |s, b| s + &format!("{b:02x}"));
    assert_eq!(id, sum);
    // The image is the bundle's copy, at its content address.
    let sum: String = sha2::Sha256::digest(b"png bytes")
        .iter()
        .fold(String::new(), |s, b| s + &format!("{b:02x}"));
    assert_eq!(
        std::fs::read(dir.join(format!("assets/{sum}.png"))).unwrap(),
        b"png bytes"
    );
    let overview = std::fs::read_to_string(dir.join("pages/overview.html")).unwrap();
    assert!(
        overview.contains(&format!("/docs/engine/1-2/_assets/{sum}.png")),
        "{overview}"
    );
    let packed = std::fs::read(out.join("engine-1-2.tar.zst")).unwrap();
    let tar = zstd::decode_all(packed.as_slice()).unwrap();
    let mut archive = tar::Archive::new(tar.as_slice());
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().display().to_string())
        .collect();
    assert_eq!(names.len(), on_disk.len() + 1);
    assert!(names.contains(&"engine/1-2/manifest.json".to_owned()));
}

#[test]
fn a_broken_link_fails_the_build() {
    let (tmp, mut options) = fixture("broken");
    let repo = PathBuf::from(&options.repo);
    std::fs::write(
        repo.join("docs/guides/bad.md"),
        "# Bad\n\n[gone](/docs/engine/1-2/nope) and [other](/docs/sarathi/x).\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "bad"]);
    git(&repo, &["tag", "-f", "v1.2.0"]);
    let err = tool::build(&options).unwrap_err();
    assert!(err.starts_with("broken links:\n"), "{err}");
    assert!(err.contains("/docs/engine/1-2/nope is not a page"), "{err}");
    assert!(
        err.contains("/docs/sarathi/x links to docs of an unknown product"),
        "{err}"
    );
    // An allowed product is not broken; the missing page still is.
    options.link_products = vec!["sarathi".into()];
    let err = tool::build(&options).unwrap_err();
    assert!(!err.contains("sarathi"), "{err}");
    std::fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn picture_pair_bundles_both_assets_without_raw_picture() {
    use sha2::Digest;

    let (tmp, options) = fixture("picture-pair");
    let repo = PathBuf::from(&options.repo);
    std::fs::create_dir_all(repo.join("docs/assets")).unwrap();
    std::fs::write(repo.join("docs/assets/arch-light.svg"), "<svg>light</svg>").unwrap();
    std::fs::write(repo.join("docs/assets/arch-dark.svg"), "<svg>dark</svg>").unwrap();
    std::fs::write(
        repo.join("docs/guides/arch.md"),
        "# Architecture\n\n<picture>\n  <source media=\"(prefers-color-scheme: dark)\" srcset=\"../assets/arch-dark.svg\">\n  <img src=\"../assets/arch-light.svg\" alt=\"Diagram &amp; flow\">\n</picture>\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "picture pair"]);
    git(&repo, &["tag", "-f", "v1.2.0"]);

    tool::build(&options).unwrap();
    let dir = options.out.join("engine/1-2");
    let html = std::fs::read_to_string(dir.join("pages/guides/arch.html")).unwrap();
    let hash = |b: &[u8]| -> String {
        sha2::Sha256::digest(b)
            .iter()
            .fold(String::new(), |s, byte| s + &format!("{byte:02x}"))
    };
    let light_asset = format!("/docs/engine/1-2/_assets/{}.svg", hash(b"<svg>light</svg>"));
    let dark_asset = format!("/docs/engine/1-2/_assets/{}.svg", hash(b"<svg>dark</svg>"));
    assert!(html.contains("class=\"vy-img-light\""), "{html}");
    assert!(html.contains("class=\"vy-img-dark\""), "{html}");
    assert!(html.contains(&light_asset), "{html}");
    assert!(html.contains(&dark_asset), "{html}");
    assert!(html.contains("alt=\"Diagram &amp; flow\""), "{html}");
    assert!(!html.contains("<picture"), "{html}");
    assert!(!html.contains("raw.githubusercontent.com"), "{html}");
    assert_eq!(vyasa_themes::sanitize_docs_html(&html), html);
    std::fs::remove_dir_all(tmp).unwrap();
}
