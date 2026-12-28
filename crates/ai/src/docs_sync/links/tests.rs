#![allow(clippy::unwrap_used)]

use serde_json::json;

use super::*;

fn version(base: &str, pages: &[(&str, &str, &str)]) -> Version {
    Version {
        base: base.to_owned(),
        pages: pages
            .iter()
            .map(|(path, title, text)| DocPage {
                path: (*path).to_owned(),
                title: (*title).to_owned(),
                text: (*text).to_owned(),
            })
            .collect(),
        redirects: Vec::new(),
    }
}

fn old() -> Version {
    version(
        "/docs/engine/1",
        &[
            ("", "Engine", "The engine."),
            ("install", "Install", "Run the installer."),
            ("tune", "Tuning", "Set the limits."),
            ("flags", "Flags", "Every flag."),
        ],
    )
}

/// `install` stays, `tune` is renamed with the same words, `flags` goes.
fn new(base: &str) -> Version {
    version(
        base,
        &[
            ("", "Engine", "The engine."),
            ("install", "Install", "Run the new installer."),
            ("tuning", "Performance", "Set the limits."),
        ],
    )
}

fn moved(to: &str) -> Broken {
    Broken::Moved { to: to.to_owned() }
}

fn check(after: Option<Version>, href: &str) -> Option<Broken> {
    let changes = [Change {
        before: old(),
        after,
    }];
    judge(&changes, &["example.org".to_owned()], href)
}

#[test]
fn a_replaced_version_breaks_only_the_addresses_that_stopped_opening() {
    let after = || Some(new("/docs/engine/1"));
    assert_eq!(check(after(), "/docs/engine/1/install"), None);
    assert_eq!(check(after(), "/docs/engine/1"), None);
    assert_eq!(
        check(after(), "https://example.org/docs/engine/1/tune/#limits"),
        Some(moved("/docs/engine/1/tuning"))
    );
    assert_eq!(check(after(), "/docs/engine/1/flags"), Some(Broken::Gone));
}

#[test]
fn a_link_that_was_never_open_or_is_not_ours_is_left_alone() {
    let after = || Some(new("/docs/engine/1"));
    for href in [
        "/docs/engine/1/never",
        "/docs/engine",
        "/docs/engine/10/flags",
        "/docs/engine/0/flags",
        "https://elsewhere.org/docs/engine/1/flags",
        "flags",
        "#flags",
    ] {
        assert_eq!(check(after(), href), None, "{href}");
    }
}

#[test]
fn a_redirect_in_the_new_bundle_keeps_the_link() {
    let mut after = new("/docs/engine/1");
    after
        .redirects
        .push(("tune".to_owned(), "tuning".to_owned()));
    assert_eq!(check(Some(after), "/docs/engine/1/tune"), None);
}

#[test]
fn a_retired_version_moves_to_its_successor() {
    let after = || Some(new("/docs/engine/2"));
    assert_eq!(
        check(after(), "/docs/engine/1"),
        Some(moved("/docs/engine/2"))
    );
    assert_eq!(
        check(after(), "/docs/engine/1/install"),
        Some(moved("/docs/engine/2/install"))
    );
    assert_eq!(
        check(after(), "/docs/engine/1/tune"),
        Some(moved("/docs/engine/2/tuning"))
    );
    assert_eq!(check(after(), "/docs/engine/1/flags"), Some(Broken::Gone));
    assert_eq!(check(None, "/docs/engine/1/install"), Some(Broken::Gone));
}

#[test]
fn a_move_is_proposed_only_when_one_page_is_clearly_the_old_one() {
    let after = version(
        "/docs/engine/1",
        &[
            ("a", "Tuning", "Set the limits."),
            ("b", "Tuning", "Set the limits."),
        ],
    );
    assert_eq!(
        check(Some(after), "/docs/engine/1/tune"),
        Some(Broken::Gone)
    );
}

#[test]
fn a_renamed_page_with_new_words_is_found_by_its_title() {
    let after = version("/docs/engine/1", &[("tuning", "Tuning", "Other words.")]);
    assert_eq!(
        check(Some(after), "/docs/engine/1/tune"),
        Some(moved("/docs/engine/1/tuning"))
    );
}

#[test]
fn entries_and_menus_are_both_read() {
    let document = BlockDocument::from_json(json!({"schema_version": 1, "blocks": [{
        "kind": "paragraph",
        "attrs": {"text": "<a href=\"/docs/engine/1/flags\">flags</a>"}
    }]}))
    .unwrap();
    let changes = [Change {
        before: old(),
        after: Some(new("/docs/engine/1")),
    }];
    let found = findings(
        &changes,
        &[],
        [(7, &document)],
        [(3, "/docs/engine/1/tune"), (4, "/about")],
        Utc::now(),
        |_| true,
    );
    assert_eq!(
        found,
        [
            Finding {
                holder: Holder::Entry {
                    id: 7,
                    block: vec![0]
                },
                href: "/docs/engine/1/flags".to_owned(),
                text: "flags".to_owned(),
                broken: Broken::Gone,
                flag: false,
            },
            Finding {
                holder: Holder::Menu { item: 3 },
                href: "/docs/engine/1/tune".to_owned(),
                text: String::new(),
                broken: Broken::Moved {
                    to: "/docs/engine/1/tuning".to_owned()
                },
                flag: false,
            },
        ]
    );
}

#[test]
fn a_redirect_that_leads_nowhere_does_not_keep_the_link() {
    let mut after = new("/docs/engine/1");
    for (from, to) in [("tune", "old-tuning"), ("old-tuning", "nowhere")] {
        after.redirects.push((from.to_owned(), to.to_owned()));
    }
    // The page is still found by its words.
    assert_eq!(
        check(Some(after), "/docs/engine/1/tune"),
        Some(moved("/docs/engine/1/tuning"))
    );
}

#[test]
fn a_redirect_out_of_the_docs_keeps_the_link_and_is_where_it_moves() {
    for to in ["/blog/tuning", "https://elsewhere.org/tuning"] {
        let mut after = new("/docs/engine/1");
        after.redirects.push(("tune".to_owned(), to.to_owned()));
        assert_eq!(check(Some(after), "/docs/engine/1/tune"), None, "{to}");
        let mut after = new("/docs/engine/2");
        after.redirects.push(("tune".to_owned(), to.to_owned()));
        assert_eq!(
            check(Some(after), "/docs/engine/1/tune"),
            Some(moved(to)),
            "{to}"
        );
    }
}

#[test]
fn a_button_whose_page_is_gone_is_for_a_person() {
    let document = BlockDocument::from_json(json!({"schema_version": 1, "blocks": [
        {"kind": "button", "attrs": {"label": "Flags", "href": "/docs/engine/1/flags"}},
        {"kind": "button", "attrs": {"label": "Tuning", "href": "/docs/engine/1/tune"}}
    ]}))
    .unwrap();
    let changes = [Change {
        before: old(),
        after: Some(new("/docs/engine/1")),
    }];
    let found = findings(&changes, &[], [(7, &document)], [], Utc::now(), |_| true);
    let flags: Vec<_> = found.iter().map(|finding| finding.flag).collect();
    // A moved button only gets a new address.
    assert_eq!(flags, [true, false], "{found:?}");
}

#[test]
fn a_page_path_is_percent_encoded_and_an_entries_redirect_target_is_not() {
    let pages = [("setup#linux", "Install", "Run the installer.")];
    assert_eq!(
        check(
            Some(version("/docs/engine/1", &pages)),
            "/docs/engine/1/install"
        ),
        Some(moved("/docs/engine/1/setup%23linux"))
    );
    let mut after = new("/docs");
    after
        .redirects
        .push(("tune".to_owned(), "install#limits".to_owned()));
    let changes = [Change {
        before: version("/docs", &[("tune", "Tuning", "Set the limits.")]),
        after: Some(version("/docs", &[])),
    }];
    assert_eq!(judge(&changes, &[], "/docs/tune"), Some(Broken::Gone));
    after.pages.retain(|page| page.path != "tune");
    assert!(still_opens([&after], [], [], &[], "/docs/tune"));
}

#[test]
fn a_bundle_redirect_target_is_a_page_name_whatever_is_in_it() {
    let pages = [("install%20guide#x?", "Guide", "The guide.")];
    let redirect = ("old".to_owned(), "install%20guide#x?".to_owned());
    let mut before = version("/docs/engine/1", &pages);
    before.redirects.push(redirect.clone());
    let changes = [Change {
        before: before.clone(),
        after: Some(version("/docs/engine/1", &[])),
    }];
    assert_eq!(
        judge(&changes, &[], "/docs/engine/1/old"),
        Some(Broken::Gone)
    );
    // The new version has another address, and the same redirect.
    let changes = [Change {
        before,
        after: Some(Version {
            base: "/docs/engine/2".to_owned(),
            ..changes[0].before.clone()
        }),
    }];
    assert_eq!(
        judge(&changes, &[], "/docs/engine/1/old"),
        Some(moved("/docs/engine/2/install%2520guide%23x%3F"))
    );
}

#[test]
fn an_address_another_version_serves_or_may_serve_is_not_broken() {
    let bundle = old();
    let href = "/docs/engine/1/flags";
    assert!(still_opens([&bundle], [], [], &[], href));
    assert!(still_opens([], ["/docs/engine/1"], [], &[], href));
    assert!(!still_opens([&new("/docs/engine/1")], [], [], &[], href));
    assert!(!still_opens([], ["/docs/engine/2"], [], &[], href));

    // An entry below a bundle's address is never shown; a redirect is.
    let mut entries = version("/docs", &[("engine/1/flags", "Flags", "Flags.")]);
    let after = new("/docs/engine/1");
    assert!(still_opens([&entries], [], [], &[], href));
    assert!(!still_opens([&entries, &after], [], [], &[], href));
    entries.pages = version("/docs", &[("flags", "Flags", "Flags.")]).pages;
    let redirect = ("engine/1/flags".to_owned(), "flags".to_owned());
    entries.redirects.push(redirect);
    assert!(still_opens([&entries, &after], [], [], &[], href));

    // A redirect to a page the bundle hides leads nowhere.
    entries.pages = version("/docs", &[("engine/1/flags", "Flags", "Flags.")]).pages;
    entries.redirects = vec![("engine/1/old".to_owned(), "engine/1/flags".to_owned())];
    let old_href = "/docs/engine/1/old";
    assert!(still_opens([&entries], [], [], &[], old_href));
    assert!(!still_opens([&entries, &after], [], [], &[], old_href));
    // One to the bundle's own page leads there.
    entries.redirects = vec![("engine/1/old".to_owned(), "engine/1/install".to_owned())];
    assert!(still_opens([&entries, &after], [], [], &[], old_href));
}

#[test]
fn a_page_is_not_said_to_have_moved_to_an_address_that_does_not_open() {
    let changes = [Change {
        before: old(),
        after: Some(new("/docs/engine/2")),
    }];
    let document = BlockDocument::from_json(json!({"schema_version": 1, "blocks": [{
        "kind": "paragraph",
        "attrs": {"text": "<a href=\"/docs/engine/1/install\">it</a>"}
    }]}))
    .unwrap();
    let found = findings(&changes, &[], [(7, &document)], [], Utc::now(), |_| false);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].broken, Broken::Gone);

    let after = new("/docs/engine/2");
    assert!(lands([&after], [], [], &[], "/docs/engine/2/install"));
    assert!(!lands([&after], [], [], &[], "/docs/engine/2/missing"));
    assert!(lands([&after], [], [], &[], "https://example.com/x"));
    assert!(lands([&after], [], [], &[], "/blog/x"));
}

#[test]
fn a_chain_of_five_redirects_opens_and_leads_to_its_page() {
    let mut before = old();
    for (from, to) in [
        ("a", "b"),
        ("b", "c"),
        ("c", "d"),
        ("d", "e"),
        ("e", "install"),
    ] {
        before.redirects.push((from.to_owned(), to.to_owned()));
    }
    let changes = [Change {
        before,
        after: Some(new("/docs/engine/1")),
    }];
    assert_eq!(
        judge(&changes, &[], "/docs/engine/1/a"),
        Some(moved("/docs/engine/1/install"))
    );
}

#[test]
fn a_front_page_a_bundle_no_longer_has_is_gone() {
    let rootless = [("install", "Install", "Run the installer.")];
    for base in ["/docs/engine/1", "/docs/engine/2"] {
        assert_eq!(
            check(Some(version(base, &rootless)), "/docs/engine/1"),
            Some(Broken::Gone),
            "{base}"
        );
    }
}

#[test]
fn the_docs_routes_answer_before_any_page() {
    let latest = ["/docs/engine/2"];
    let after = new("/docs/engine/2");
    // `/docs/{product}` is the latest channel; nothing below it is.
    assert!(still_opens([&after], [], latest, &[], "/docs/engine"));
    assert!(!still_opens([&after], [], [], &[], "/docs/engine"));
    assert!(!still_opens(
        [&after],
        [],
        latest,
        &[],
        "/docs/engine/install"
    ));
    // It wins over an entry with that address.
    let entries = version("/docs", &[("engine", "Engine", "Engine.")]);
    let empty = version("/docs/engine/2", &[]);
    assert!(still_opens([&entries], [], [], &[], "/docs/engine"));
    assert!(!still_opens(
        [&entries, &empty],
        [],
        latest,
        &[],
        "/docs/engine"
    ));
    // A dotted version is the hyphenated channel.
    let dotted = new("/docs/engine/1-0");
    assert!(still_opens(
        [&dotted],
        [],
        [],
        &[],
        "/docs/engine/1.0/install"
    ));
    assert!(!still_opens(
        [&dotted],
        [],
        [],
        &[],
        "/docs/engine/1.0/missing"
    ));
    assert!(still_opens(
        [],
        ["/docs/engine/1-0"],
        [],
        &[],
        "/docs/engine/1.0/x"
    ));
}

#[test]
fn an_entry_redirect_is_read_as_a_browser_asks_for_it() {
    let after = version("/docs/engine/1", &[("my page", "Mine", "Mine.")]);
    let mut entries = version("/docs", &[]);
    for (from, to) in [
        ("a", "engine/1/my%20page"),
        ("b", "engine/1/missing%20page"),
    ] {
        entries.redirects.push((from.to_owned(), to.to_owned()));
    }
    assert!(still_opens([&entries, &after], [], [], &[], "/docs/a"));
    assert!(!still_opens([&entries, &after], [], [], &[], "/docs/b"));

    let hosts = ["own.host".to_owned()];
    for from in ["/docs/old?v=1", "/docs/old#part"] {
        assert_eq!(entry_redirect(&hosts, from, "/docs/new".to_owned()), None);
    }
    let read = |to: &str| {
        entry_redirect(&hosts, "/docs/caf%C3%A9", to.to_owned()).expect("a plain source")
    };
    assert_eq!(
        read("https://own.host/docs/engine/1/x?q#h"),
        ("/docs/café".to_owned(), "/docs/engine/1/x?q#h".to_owned())
    );
    assert_eq!(read("//own.host").1, "/");
    assert_eq!(
        read("https://other.host/docs/x").1,
        "https://other.host/docs/x"
    );
    assert_eq!(
        read("/blog?at=https://own.host").1,
        "/blog?at=https://own.host"
    );
}

#[test]
fn a_chain_of_redirects_stops_at_the_hop_limit() {
    let chain = |length: usize| {
        let mut entries = version("/docs", &[("end", "End", "End.")]);
        for at in 0..length {
            let to = if at + 1 == length {
                "end".to_owned()
            } else {
                format!("hop{}", at + 1)
            };
            entries.redirects.push((format!("hop{at}"), to));
        }
        entries
    };
    assert!(still_opens([&chain(5)], [], [], &[], "/docs/hop0"));
    assert!(!still_opens([&chain(6)], [], [], &[], "/docs/hop0"));
}
