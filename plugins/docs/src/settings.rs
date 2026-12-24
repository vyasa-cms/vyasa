//! The plugin's settings form and what the importer makes of it.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::github;
use crate::sync::{Config, DEFAULT_MAX_PAGES, MAX_PAGES_CEILING, MIN_MAX_PAGES};

/// Most distinct branches or tags versions may be read from.
const MAX_REFS: usize = 4;

/// Most older versions one site may declare.
pub const MAX_VERSIONS: usize = 12;

/// The values the operator saved, with defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `https://github.com/owner/name`.
    pub repo_url: String,
    /// Branch to follow.
    pub branch: String,
    /// Folder holding the docs.
    pub folder: String,
    /// Access token (write-only in the admin).
    pub token: String,
    /// Shared secret for the webhook (write-only in the admin).
    pub webhook_secret: String,
    /// Minutes between checks when no webhook arrives.
    pub poll_minutes: u64,
    /// Label of the version served at `/docs`; empty when unversioned.
    pub latest_version: String,
    /// What the version switcher calls the latest version.
    pub latest_label: String,
    /// Older versions, one `label = folder` per line.
    pub versions: String,
    /// Labels of older versions that are unreleased (comma or space separated).
    pub unreleased_versions: String,
    /// Section lines, see [`parse_sections`].
    pub sections: String,
    /// Breadcrumb root label.
    pub docs_title: String,
    /// Search box placeholder.
    pub search_placeholder: String,
    /// Most documents one sync may list ("Maximum docs pages"), as saved;
    /// [`Settings::sync_config`] checks the range.
    pub max_pages: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            repo_url: String::new(),
            branch: "main".to_owned(),
            folder: "docs".to_owned(),
            token: String::new(),
            webhook_secret: String::new(),
            poll_minutes: 60,
            latest_version: String::new(),
            latest_label: "Latest".to_owned(),
            versions: String::new(),
            unreleased_versions: String::new(),
            sections: String::new(),
            docs_title: "Docs".to_owned(),
            search_placeholder: "Search the docs".to_owned(),
            max_pages: DEFAULT_MAX_PAGES as u64,
        }
    }
}

impl Settings {
    /// Reads the JSON object `init` receives; missing or mistyped values
    /// fall back to the defaults.
    #[must_use]
    pub fn from_json(json: &str) -> Self {
        let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        let d = Self::default();
        let text = |k: &str, fallback: &str| {
            v[k].as_str()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| fallback.to_owned())
        };
        let raw = |k: &str| v[k].as_str().map(str::to_owned).unwrap_or_default();
        Self {
            repo_url: raw("repo_url").trim().to_owned(),
            branch: text("branch", &d.branch),
            folder: v["folder"]
                .as_str()
                .map_or(d.folder.clone(), |s| s.trim().to_owned()),
            token: raw("token").trim().to_owned(),
            webhook_secret: raw("webhook_secret"),
            poll_minutes: v["poll_minutes"]
                .as_u64()
                .or_else(|| v["poll_minutes"].as_f64().map(|f| f as u64))
                .unwrap_or(d.poll_minutes)
                .clamp(5, 1440),
            latest_version: raw("latest_version").trim().to_owned(),
            latest_label: text("latest_label", &d.latest_label),
            versions: raw("versions"),
            unreleased_versions: raw("unreleased_versions").trim().to_owned(),
            sections: raw("sections"),
            docs_title: text("docs_title", &d.docs_title),
            search_placeholder: text("search_placeholder", &d.search_placeholder),
            max_pages: page_limit(&v["max_pages"], d.max_pages),
        }
    }

    /// Stored form (kv), the inverse of [`Settings::from_json`].
    #[must_use]
    pub fn to_json(&self) -> String {
        json!({
            "repo_url": self.repo_url, "branch": self.branch, "folder": self.folder, "token": self.token,
            "webhook_secret": self.webhook_secret, "poll_minutes": self.poll_minutes,
            "latest_version": self.latest_version, "latest_label": self.latest_label, "versions": self.versions, "unreleased_versions": self.unreleased_versions, "sections": self.sections,
            "docs_title": self.docs_title, "search_placeholder": self.search_placeholder,
            "max_pages": self.max_pages,
        })
        .to_string()
    }

    /// The labels marked unreleased.
    #[must_use]
    pub fn unreleased(&self) -> Vec<String> {
        self.unreleased_versions
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Whether a repository has been set at all.
    #[must_use]
    pub fn configured(&self) -> bool {
        !self.repo_url.is_empty()
    }

    /// The importer's configuration.
    ///
    /// # Errors
    /// A message for the operator naming the setting that is wrong.
    pub fn sync_config(&self) -> Result<Config, String> {
        let repo = github::parse_repo(&self.repo_url).map_err(|e| format!("Repository: {e}"))?;
        let folder = github::folder_segments(&self.folder).map_err(|e| format!("Folder: {e}"))?;
        if self.branch.is_empty()
            || self.branch.len() > 200
            || self
                .branch
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("Branch: must be a branch name without spaces".to_owned());
        }
        let (versions, version_refs) = parse_versions(&self.versions)?;
        let sections = parse_sections(&self.sections)?;
        let max_pages = usize::try_from(self.max_pages)
            .ok()
            .filter(|n| (MIN_MAX_PAGES..=MAX_PAGES_CEILING).contains(n))
            .ok_or_else(|| {
                format!("Maximum docs pages: between {MIN_MAX_PAGES} and {MAX_PAGES_CEILING}")
            })?;
        Ok(Config {
            repo,
            branch: self.branch.clone(),
            folder,
            token: Some(self.token.clone()).filter(|t| !t.is_empty()),
            latest_version: self.latest_version.clone(),
            versions,
            version_refs,
            unreleased: self.unreleased(),
            sections,
            max_pages,
        })
    }
}

/// The saved "Maximum docs pages": the default when it is absent or blank.
/// Not clamped: anything that is not a whole number reads as 0, which
/// [`Settings::sync_config`] refuses by name, so a typo is an error the
/// operator reads, not a silent change of limit.
fn page_limit(v: &Value, default: u64) -> u64 {
    match v {
        Value::Null => default,
        Value::String(t) if t.trim().is_empty() => default,
        Value::String(t) => t.trim().parse().unwrap_or(0),
        Value::Number(n) => n.as_u64().unwrap_or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= 1e15)
                .map_or(0, |f| f as u64)
        }),
        _ => 0,
    }
}

/// The versions in order, and the ref of each version that has one.
pub type ParsedVersions = (Vec<(String, Vec<String>)>, BTreeMap<String, String>);

/// A branch or tag name an operator typed: no spaces or control characters.
fn valid_ref(r: &str) -> bool {
    !r.is_empty() && r.len() <= 200 && !r.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Version lines: `label = folder`, or `label = folder @ ref` when that
/// version is read from another branch or tag of the repository.
///
/// Returns the versions in order and the ref of each version that has one.
///
/// # Errors
/// A message naming the bad line.
pub fn parse_versions(text: &str) -> Result<ParsedVersions, String> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut refs: BTreeMap<String, String> = BTreeMap::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (label, folder) = line
            .split_once('=')
            .ok_or_else(|| format!("Older versions: `{line}` is not `label = folder`"))?;
        let label = label.trim();
        if label.is_empty()
            || label.len() > 40
            || !label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        {
            return Err(format!(
                "Older versions: `{label}` is not a usable version label (letters, digits, . - _)"
            ));
        }
        let (folder, git_ref) = match folder.rsplit_once('@') {
            Some((f, r)) => (f, Some(r.trim())),
            None => (folder, None),
        };
        if let Some(r) = git_ref {
            if !valid_ref(r) {
                return Err(format!(
                    "Older versions: `{r}` is not a branch or tag name (after the @ in `{line}`)"
                ));
            }
            refs.insert(label.to_owned(), r.to_owned());
        }
        let folder = github::folder_segments(folder).map_err(|e| format!("Older versions: {e}"))?;
        if out.iter().any(|(l, _)| l == label) {
            return Err(format!("Older versions: {label} appears twice"));
        }
        out.push((label.to_owned(), folder));
    }
    if out.len() > MAX_VERSIONS {
        return Err(format!("Older versions: at most {MAX_VERSIONS}"));
    }
    let distinct: std::collections::BTreeSet<&String> = refs.values().collect();
    if distinct.len() > MAX_REFS {
        return Err(format!(
            "Older versions: at most {MAX_REFS} different branches or tags"
        ));
    }
    Ok((out, refs))
}

/// Most doc sections one site may declare.
pub const MAX_SECTIONS: usize = 8;

/// One doc section: a URL prefix, a title, a folder, optionally a ref,
/// and optionally its own GitHub repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionDef {
    /// URL segment below the docs base (`sql` serves `/docs/sql/...`).
    pub slug: String,
    /// Title shown as the breadcrumb root.
    pub title: String,
    /// Folder holding the section's Markdown, as path segments.
    pub folder: Vec<String>,
    /// Branch or tag it is read from, when not the plugin's branch.
    pub git_ref: Option<String>,
    /// Separate repository holding this section, when not the plugin's `repo_url`.
    pub repo: Option<github::Repo>,
}

/// Section lines: `slug = Title | folder [@ ref] [| https://github.com/owner/name]`.
///
/// # Errors
/// A message naming the bad line.
pub fn parse_sections(text: &str) -> Result<Vec<SectionDef>, String> {
    let mut out: Vec<SectionDef> = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let bad = || format!("Sections: `{line}` is not `slug = Title | folder`");
        let (slug, rest) = line.split_once('=').ok_or_else(bad)?;
        let (title, after_title) = rest.split_once('|').ok_or_else(bad)?;
        let (folder, repo) = match after_title.rsplit_once('|') {
            Some((f, r)) if r.trim().starts_with("https://github.com/") => {
                let parsed =
                    github::parse_repo(r.trim()).map_err(|e| format!("Sections: `{line}`: {e}"))?;
                (f, Some(parsed))
            }
            _ => (after_title, None),
        };
        let slug = slug.trim();
        // One or two segments (`engine` or `engine/0.2`): a product and one of its versions.
        let segments: Vec<&str> = slug.split('/').collect();
        if slug.len() > 40
            || segments.len() > 2
            || segments.iter().any(|seg| {
                seg.is_empty()
                    || seg.starts_with('.')
                    || !seg.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'
                    })
            })
        {
            return Err(format!(
                "Sections: `{slug}` is not a usable slug (lowercase letters, digits, - and ., at most one `/`)"
            ));
        }
        let title = title.trim();
        if title.is_empty() || title.len() > 80 || title.chars().any(char::is_control) {
            return Err(format!("Sections: `{slug}` needs a title"));
        }
        let (folder, git_ref) = match folder.rsplit_once('@') {
            Some((f, r)) => (f, Some(r.trim())),
            None => (folder, None),
        };
        if let Some(r) = git_ref {
            if !valid_ref(r) {
                return Err(format!(
                    "Sections: `{r}` is not a branch or tag name (in `{line}`)"
                ));
            }
        }
        let folder = github::folder_segments(folder).map_err(|e| format!("Sections: {e}"))?;
        if out.iter().any(|d| d.slug == slug) {
            return Err(format!("Sections: {slug} appears twice"));
        }
        out.push(SectionDef {
            slug: slug.to_owned(),
            title: title.to_owned(),
            folder,
            git_ref: git_ref.map(str::to_owned),
            repo,
        });
    }
    if out.len() > MAX_SECTIONS {
        return Err(format!("Sections: at most {MAX_SECTIONS}"));
    }
    Ok(out)
}

/// The `register-admin` form.
#[must_use]
pub fn admin_form() -> Value {
    admin_form_with("Last sync: never.")
}

/// The form with the sync status line in the "Sync now" field's help.
#[must_use]
pub fn admin_form_with(status_line: &str) -> Value {
    let mut form = json!({
        "title": "Documentation",
        "description": "Imports Markdown from a GitHub repository into the Docs section. Pages that come from the repository are read-only here: edit them on GitHub and they follow within the polling interval, or at once through the webhook.",
        "fields": [
            {"key": "repo_url", "label": "Repository", "type": "text", "help": "https://github.com/owner/name"},
            {"key": "branch", "label": "Branch", "type": "text", "default": "main"},
            {"key": "folder", "label": "Folder", "type": "text", "default": "docs", "help": "The folder with the Markdown files; leave empty for the repository root."},
            {"key": "token", "label": "Access token", "type": "secret", "help": "Only for a private repository, or to raise GitHub's rate limit. A fine-grained token with read access to Contents is enough."},
            {"key": "webhook_secret", "label": "Webhook secret", "type": "secret", "help": "Add a GitHub webhook (push events, content type application/json) to /api/v1/plugin/vyasa-docs/webhook with this secret to sync on every push."},
            {"key": "poll_minutes", "label": "Check every (minutes)", "type": "number", "default": 60, "help": "Between 5 and 1440. A check with nothing new costs one conditional request."},
            {"key": "latest_version", "label": "Latest version label", "type": "text", "help": "Leave empty for unversioned docs. Pages without a version belong to this one and are served at /docs."},
            {"key": "latest_label", "label": "Name for the latest version", "type": "text", "default": "Latest"},
            {"key": "versions", "label": "Older versions", "type": "textarea", "help": "One per line: `v1 = docs-v1` (label = folder in the same repository), or `next = docs @ main` to read a version from another branch or tag. They are served at /docs/<label>/ and carry a notice pointing to the latest."},
            {"key": "sections", "label": "Sections", "type": "textarea", "help": "One per line: `sql = SQL reference | reference/sql` (slug = title | folder in the repository), optionally `| folder @ branch-or-tag`, and optionally `| https://github.com/owner/name` to read that section from another repository. Each is served at /docs/<slug> with its own sidebar; a slug may be `product/version` (`engine/0.2`), served at /docs/engine/0.2. At most 8."},
            {"key": "unreleased_versions", "label": "Unreleased versions", "type": "text", "help": "Labels from the list above, separated by commas, that document unreleased code (for example `next`). The switcher marks them and their notice says so."},
            {"key": "docs_title", "label": "Breadcrumb root", "type": "text", "default": "Docs"},
            {"key": "search_placeholder", "label": "Search placeholder", "type": "text", "default": "Search the docs"},
            {"key": "max_pages", "label": "Maximum docs pages", "type": "number", "default": DEFAULT_MAX_PAGES, "help": format!("Most Markdown files one sync reads, over the main folder, every older version and every section together. A sync that finds more stops before it changes anything, so a wrong folder cannot flood the site. Between {MIN_MAX_PAGES} and {MAX_PAGES_CEILING} (the most a docs sidebar shows); the sync status warns at {NEAR}% of it.", NEAR = crate::sync::NEAR_LIMIT_PERCENT)}
        ]
    });
    if let Some(fields) = form["fields"].as_array_mut() {
        fields.insert(0, crate::status::field(status_line));
    }
    form
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreleased_labels_split_on_commas_and_spaces() {
        let s = Settings::from_json(r#"{"unreleased_versions":"next, v3  edge"}"#);
        assert_eq!(s.unreleased(), ["next", "v3", "edge"]);
        assert!(Settings::default().unreleased().is_empty());
        assert_eq!(Settings::from_json(&s.to_json()), s);
    }

    #[test]
    fn section_lines_parse_and_bad_ones_name_the_line() {
        let v = parse_sections(
            "# c\nsql = SQL reference | reference/sql\npy = Python API | ref/py @ main\n",
        )
        .unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].slug, "sql");
        assert_eq!(v[0].folder, ["reference", "sql"]);
        assert_eq!(v[0].repo, None);
        assert_eq!(v[1].git_ref.as_deref(), Some("main"));
        assert_eq!(v[1].repo, None);
        let nested = parse_sections("engine/0.2 = Engine 0.2 | docs @ v0.2.0").unwrap();
        assert_eq!(nested[0].slug, "engine/0.2");
        let other = parse_sections(
            "plat/0.1 = Platform 0.1 | docs @ v0.1.0 | https://github.com/other/plat\n\
             cli = CLI | docs/cli | https://github.com/other/cli",
        )
        .unwrap();
        assert_eq!(other[0].git_ref.as_deref(), Some("v0.1.0"));
        assert_eq!(
            other[0].repo,
            Some(github::Repo {
                owner: "other".into(),
                name: "plat".into()
            })
        );
        assert_eq!(other[1].git_ref, None);
        assert_eq!(
            other[1].repo,
            Some(github::Repo {
                owner: "other".into(),
                name: "cli".into()
            })
        );
        let pipe_folder = parse_sections("docs = Docs | a|b").unwrap();
        assert_eq!(pipe_folder[0].folder, vec!["a|b"]);
        assert_eq!(pipe_folder[0].repo, None);
        let pipe_folder_and_repo =
            parse_sections("docs = Docs | a|b | https://github.com/other/docs").unwrap();
        assert_eq!(pipe_folder_and_repo[0].folder, vec!["a|b"]);
        assert_eq!(
            pipe_folder_and_repo[0].repo,
            Some(github::Repo {
                owner: "other".into(),
                name: "docs".into()
            })
        );
        let bad_repo = "plat = Platform | docs | https://github.com/only-owner";
        let err = parse_sections(bad_repo).unwrap_err();
        assert!(
            err.starts_with("Sections:") && err.contains(bad_repo),
            "{err}"
        );
        let empty_gh_repo = "plat = Platform | docs | https://github.com/";
        let err = parse_sections(empty_gh_repo).unwrap_err();
        assert!(
            err.starts_with("Sections:") && err.contains(empty_gh_repo),
            "{err}"
        );
        for bad in [
            "a/b/c = T | x",
            "a//b = T | x",
            "/a = T | x",
            ".a = T | x",
            "sql SQL | x",
            "sql = SQL x",
            "SQL = T | x",
            "a = | x",
            "a = T | ../x",
            "a = T | x @ b b",
        ] {
            assert!(
                parse_sections(bad).unwrap_err().starts_with("Sections:"),
                "{bad}"
            );
        }
        assert!(parse_sections("a = A | x\na = B | y")
            .unwrap_err()
            .contains("twice"));
        let many: String = (0..9).map(|i| format!("s{i} = T | f{i}\n")).collect();
        assert!(parse_sections(&many).is_err());
    }

    #[test]
    fn defaults_apply_to_an_empty_or_broken_config() {
        for j in ["", "{}", "null", "[1]"] {
            let s = Settings::from_json(j);
            assert_eq!(s.branch, "main");
            assert_eq!(s.folder, "docs");
            assert_eq!(s.poll_minutes, 60);
            assert!(!s.configured());
        }
    }

    #[test]
    fn values_round_trip_and_the_interval_is_clamped() {
        let s = Settings::from_json(
            r#"{"repo_url":" https://github.com/o/r ","branch":"dev","folder":"","token":"t","webhook_secret":"w","poll_minutes":1,"latest_version":"v2","versions":"v1 = docs-v1"}"#,
        );
        assert_eq!(s.repo_url, "https://github.com/o/r");
        assert_eq!(s.folder, "");
        assert_eq!(s.poll_minutes, 5);
        assert_eq!(Settings::from_json(&s.to_json()), s);
        assert_eq!(
            Settings::from_json(r#"{"poll_minutes": 99999}"#).poll_minutes,
            1440
        );
        assert_eq!(
            Settings::from_json(r#"{"poll_minutes": 30.0}"#).poll_minutes,
            30
        );
    }

    #[test]
    fn the_sync_config_validates_each_setting_by_name() {
        let ok = Settings::from_json(
            r#"{"repo_url":"https://github.com/o/r","folder":"docs/site","token":"t","versions":"v1 = old\n# comment\nv0.9 = older/x"}"#,
        );
        let c = ok.sync_config().unwrap();
        assert_eq!(c.folder, ["docs", "site"]);
        assert_eq!(c.token.as_deref(), Some("t"));
        assert_eq!(c.versions.len(), 2);
        assert!(
            Settings::from_json(r#"{"repo_url":"https://example.com/o/r"}"#)
                .sync_config()
                .unwrap_err()
                .starts_with("Repository")
        );
        assert!(
            Settings::from_json(r#"{"repo_url":"https://github.com/o/r","folder":"../x"}"#)
                .sync_config()
                .unwrap_err()
                .starts_with("Folder")
        );
        assert!(
            Settings::from_json(r#"{"repo_url":"https://github.com/o/r","branch":"a b"}"#)
                .sync_config()
                .unwrap_err()
                .starts_with("Branch")
        );
        assert!(Settings::from_json(
            r#"{"repo_url":"https://github.com/o/r","versions":"nonsense"}"#
        )
        .sync_config()
        .unwrap_err()
        .starts_with("Older versions"));
        assert!(
            Settings::from_json(r#"{"repo_url":"https://github.com/o/r"}"#)
                .sync_config()
                .unwrap()
                .token
                .is_none()
        );
    }

    #[test]
    fn the_page_limit_defaults_reads_numbers_and_refuses_out_of_range() {
        let limit = |json: &str| Settings::from_json(json).sync_config().map(|c| c.max_pages);
        assert_eq!(
            limit(r#"{"repo_url":"https://github.com/o/r"}"#),
            Ok(DEFAULT_MAX_PAGES)
        );
        assert_eq!(
            limit(r#"{"repo_url":"https://github.com/o/r","max_pages":3000}"#),
            Ok(3000)
        );
        assert_eq!(
            limit(r#"{"repo_url":"https://github.com/o/r","max_pages":"2500"}"#),
            Ok(2500)
        );
        assert_eq!(
            limit(r#"{"repo_url":"https://github.com/o/r","max_pages":100.0}"#),
            Ok(100)
        );
        for bad in ["99", "5001", "0", "-1", "12.5"] {
            let e = limit(&format!(
                r#"{{"repo_url":"https://github.com/o/r","max_pages":{bad}}}"#
            ))
            .unwrap_err();
            assert!(
                e.starts_with("Maximum docs pages: between 100 and 5000"),
                "{bad}: {e}"
            );
        }
        assert_eq!(
            limit(r#"{"repo_url":"https://github.com/o/r","max_pages":" "}"#),
            Ok(DEFAULT_MAX_PAGES)
        );
        assert!(limit(r#"{"repo_url":"https://github.com/o/r","max_pages":"lots"}"#).is_err());
        assert!(limit(r#"{"repo_url":"https://github.com/o/r","max_pages":true}"#).is_err());
        let s = Settings::from_json(r#"{"max_pages":1234}"#);
        assert_eq!(Settings::from_json(&s.to_json()).max_pages, 1234);
    }

    #[test]
    fn versions_reject_duplicates_and_odd_labels() {
        assert!(parse_versions("v1 = a\nv1 = b").is_err());
        assert!(parse_versions("v 1 = a").is_err());
        assert!(parse_versions("v1 = ../a").is_err());
        assert_eq!(parse_versions("").unwrap(), (vec![], BTreeMap::new()));
        let (v, r) = parse_versions("next = docs @ main\nv1 = old").unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(r.get("next").map(String::as_str), Some("main"));
        assert!(!r.contains_key("v1"));
        assert!(parse_versions("next = docs @ ").is_err());
        assert!(parse_versions("next = docs @ a b").is_err());
        assert!(parse_versions("a=d@r1\nb=d@r2\nc=d@r3\ne=d@r4\nf=d@r5").is_err());
    }

    #[test]
    fn the_form_declares_secrets_as_secrets_and_every_key_is_read_back() {
        let form = admin_form();
        // `sync_now` is an action, handled by `status::now_action`, never stored.
        let fields: Vec<_> = form["fields"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["key"] != "sync_now")
            .collect();
        let secret: Vec<_> = fields
            .iter()
            .filter(|f| f["type"] == "secret")
            .map(|f| f["key"].as_str().unwrap())
            .collect();
        assert_eq!(secret, ["token", "webhook_secret"]);
        let mut all = serde_json::Map::new();
        for f in &fields {
            all.insert(f["key"].as_str().unwrap().to_owned(), json!("x"));
        }
        let parsed: Value =
            serde_json::from_str(&Settings::from_json(&Value::Object(all).to_string()).to_json())
                .unwrap();
        for f in &fields {
            assert!(
                parsed.get(f["key"].as_str().unwrap()).is_some(),
                "{} is not read by Settings",
                f["key"]
            );
        }
    }
}
