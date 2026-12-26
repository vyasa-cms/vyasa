//! The addresses the old site served each entry at, worked out from its
//! settings. Only exact ones: a structure that cannot be worked out gives
//! the `?p=` form alone.

use std::collections::HashMap;

/// What an address is built from.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(super) struct Entry {
    /// Source `ID`.
    pub id: i64,
    /// `post_type`.
    pub post_type: String,
    /// `post_status`.
    pub status: String,
    /// `post_name`, percent-encoded as `WordPress` writes it in links.
    pub slug: String,
    /// `post_parent`, 0 for none.
    pub parent: i64,
    /// `post_date`: `WordPress` builds its addresses from the site's own
    /// time, not GMT.
    pub local_date: Option<chrono::NaiveDateTime>,
}

impl Entry {
    fn public(&self) -> bool {
        self.status == "publish" && !self.slug.is_empty()
    }
}

/// Source id and the exact addresses it was served at. `home` and
/// `structure` are the options `home` and `permalink_structure`.
pub(super) fn wp_addresses(
    home: &str,
    structure: &str,
    entries: &[Entry],
) -> Vec<(i64, Vec<String>)> {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return Vec::new();
    }
    let by_id: HashMap<i64, &Entry> = entries.iter().map(|e| (e.id, e)).collect();
    entries
        .iter()
        .map(|entry| {
            let (query, pretty) = if entry.post_type == "page" {
                ("page_id", page_path(structure, entry, &by_id))
            } else {
                ("p", post_path(structure, entry))
            };
            let mut all = vec![format!("{home}/?{query}={}", entry.id)];
            all.extend(pretty.map(|path| format!("{home}{path}")));
            (entry.id, all)
        })
        .collect()
}

/// `None` for anything but a published post under a structure whose every
/// tag is known (a category or author is not).
fn post_path(structure: &str, entry: &Entry) -> Option<String> {
    if entry.post_type != "post" || !structure.starts_with('/') || !entry.public() {
        return None;
    }
    let mut path = structure
        .replace("%postname%", "\0")
        .replace("%post_id%", &entry.id.to_string());
    for (tag, format) in [
        ("%year%", "%Y"),
        ("%monthnum%", "%m"),
        ("%day%", "%d"),
        ("%hour%", "%H"),
        ("%minute%", "%M"),
        ("%second%", "%S"),
    ] {
        if path.contains(tag) {
            path = path.replace(tag, &entry.local_date?.format(format).to_string());
        }
    }
    // The slug goes in last: its percent-encoding is not a tag.
    (!path.contains('%')).then(|| path.replace('\0', &entry.slug))
}

fn page_path(structure: &str, entry: &Entry, by_id: &HashMap<i64, &Entry>) -> Option<String> {
    if !structure.starts_with('/') {
        return None;
    }
    let mut slugs = Vec::new();
    let mut at = entry;
    loop {
        if !at.public() || slugs.len() > by_id.len() {
            return None;
        }
        slugs.push(at.slug.as_str());
        if at.parent == 0 {
            break;
        }
        at = by_id.get(&at.parent)?;
    }
    slugs.reverse();
    let end = if structure.ends_with('/') { "/" } else { "" };
    Some(format!("/{}{end}", slugs.join("/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, post_type: &str, slug: &str, parent: i64) -> Entry {
        Entry {
            id,
            post_type: post_type.into(),
            status: "publish".into(),
            slug: slug.into(),
            parent,
            local_date: chrono::NaiveDate::from_ymd_opt(2020, 3, 5)
                .and_then(|d| d.and_hms_opt(23, 30, 0)),
        }
    }

    fn of(structure: &str, entries: &[Entry], id: i64) -> Vec<String> {
        wp_addresses("https://old.example/", structure, entries)
            .into_iter()
            .find(|(i, _)| *i == id)
            .map(|(_, a)| a)
            .unwrap_or_default()
    }

    #[test]
    fn a_post_has_its_id_address_and_its_pretty_one() {
        let posts = [entry(7, "post", "hello", 0)];
        assert_eq!(
            of("/%year%/%monthnum%/%day%/%postname%/", &posts, 7),
            [
                "https://old.example/?p=7",
                "https://old.example/2020/03/05/hello/"
            ]
        );
        assert_eq!(
            of("/archives/%post_id%", &posts, 7)[1],
            "https://old.example/archives/7"
        );
    }

    #[test]
    fn nothing_is_guessed() {
        let posts = [entry(7, "post", "hello", 0)];
        let id_only = ["https://old.example/?p=7"];
        assert_eq!(of("", &posts, 7), id_only);
        assert_eq!(of("/%category%/%postname%/", &posts, 7), id_only);

        let mut draft = entry(8, "post", "later", 0);
        draft.status = "draft".into();
        assert_eq!(
            of("/%postname%/", &[draft], 8),
            ["https://old.example/?p=8"]
        );

        let mut undated = entry(9, "post", "undated", 0);
        undated.local_date = None;
        assert_eq!(of("/%year%/%postname%/", &[undated], 9).len(), 1);

        let book = entry(10, "book", "a-book", 0);
        assert_eq!(of("/%postname%/", &[book], 10).len(), 1);
        assert!(wp_addresses("", "/%postname%/", &posts).is_empty());
    }

    #[test]
    fn a_page_sits_under_its_parents() {
        let pages = [
            entry(2, "page", "about", 0),
            entry(3, "page", "team", 2),
            entry(4, "page", "lost", 99),
            entry(5, "page", "loop-a", 6),
            entry(6, "page", "loop-b", 5),
        ];
        assert_eq!(
            of("/%postname%/", &pages, 3),
            [
                "https://old.example/?page_id=3",
                "https://old.example/about/team/"
            ]
        );
        assert_eq!(of("/%postname%", &pages, 2)[1], "https://old.example/about");
        assert_eq!(of("/%postname%/", &pages, 4).len(), 1);
        assert_eq!(of("/%postname%/", &pages, 5).len(), 1);
    }
}
