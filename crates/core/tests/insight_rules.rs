//! The rules that pick what a weekly traffic note is about, over seeded
//! histories of 56 days with a written key, and at their edges.

#![allow(clippy::pedantic, clippy::unwrap_used)]

use chrono::{Days, NaiveDate};
use vyasa_core::insights::{judge, Finding, History, Kind, Metric, Report, Series, DAYS};

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn kinds(report: &Report) -> Vec<(Kind, String)> {
    report
        .findings
        .iter()
        .map(|f| (f.kind, f.subject.clone()))
        .collect()
}

/// A series with `before` views on each of the 49 older days and `week` on
/// each of the last 7.
fn series(name: &str, before: u64, week: u64) -> Series {
    let mut views = vec![before; DAYS - 7];
    views.resize(DAYS, week);
    Series {
        name: name.to_owned(),
        views,
    }
}

fn history(paths: Vec<Series>, referrers: Vec<Series>) -> History {
    let today = day("2026-03-01");
    History {
        today,
        oldest: today.checked_sub_days(Days::new(DAYS as u64)),
        entries: paths.iter().map(|p| p.name.clone()).collect(),
        redirects: Vec::new(),
        paths,
        referrers,
    }
}

#[derive(serde::Deserialize)]
struct Seeded {
    id: String,
    today: NaiveDate,
    posts: Vec<Post>,
    redirects: Vec<(String, String)>,
    paths: Vec<(String, Vec<u64>)>,
    referrers: Vec<(String, Vec<u64>)>,
    trends: Vec<(Kind, String)>,
}

#[derive(serde::Deserialize)]
struct Post {
    path: String,
    status: String,
}

#[test]
fn the_rules_match_the_eval_set() {
    let named = |(name, views): (String, Vec<u64>)| Series { name, views };
    let mut seen = 0;
    for line in include_str!("data/insight_histories.jsonl").lines() {
        let s: Seeded = serde_json::from_str(line).unwrap();
        let history = History {
            today: s.today,
            oldest: s.today.checked_sub_days(Days::new(DAYS as u64)),
            entries: s
                .posts
                .into_iter()
                .filter(|p| p.status == "published")
                .map(|p| p.path)
                .collect(),
            redirects: s.redirects,
            paths: s.paths.into_iter().map(named).collect(),
            referrers: s.referrers.into_iter().map(named).collect(),
        };
        let mut expected = s.trends;
        expected.sort();
        let report = judge(&history).unwrap();
        let mut found = kinds(&report);
        found.sort();
        assert_eq!(found, expected, "{}", s.id);
        assert!(report.more.is_empty(), "{}", s.id);
        seen += 1;
    }
    assert_eq!(seen, 23);
}

#[test]
fn a_short_history_gets_no_note() {
    let mut h = history(
        vec![series("/a/", 10, 100)],
        vec![series("x.example", 0, 9)],
    );
    h.oldest = h.today.checked_sub_days(Days::new(34));
    assert_eq!(judge(&h), None);
    h.oldest = None;
    assert_eq!(judge(&h), None);

    // Old enough for trends, too young to call a referrer new.
    h.oldest = h.today.checked_sub_days(Days::new(55));
    let report = judge(&h).unwrap();
    assert_eq!(kinds(&report), [(Kind::Rising, "/a/".to_owned())]);
    assert!(!report.new_referrers_judged);

    h.oldest = h.today.checked_sub_days(Days::new(56));
    let report = judge(&h).unwrap();
    assert_eq!(report.findings.len(), 2);
    assert!(report.new_referrers_judged);
}

#[test]
fn a_moved_entry_is_judged_on_one_series() {
    // Twenty a day all along, most of them under the old address until the
    // entry moved: neither a rise nor a fall.
    let old = series("/old/", 19, 0);
    let new = series("/new/", 1, 20);
    let mut h = history(vec![new], vec![]);
    h.paths.push(old);
    let rising = [(Kind::Rising, "/new/".to_owned())];
    assert_eq!(kinds(&judge(&h).unwrap()), rising);
    // Through an address in between, written without its slash.
    h.redirects = vec![
        ("/old".to_owned(), "/between/".to_owned()),
        ("/between/".to_owned(), "/new/".to_owned()),
    ];
    assert_eq!(kinds(&judge(&h).unwrap()), []);
    // An old address that an entry uses again is that entry's.
    h.entries.push("/old/".to_owned());
    let both = [rising[0].clone(), (Kind::Falling, "/old/".to_owned())];
    assert_eq!(kinds(&judge(&h).unwrap()), both);
}

#[test]
fn each_spelling_of_an_old_address_follows_its_own_redirect() {
    let moved = vec![series("/a/", 0, 20), series("/b/", 0, 20)];
    let mut h = history(moved, vec![]);
    h.paths.push(series("/old", 20, 0));
    h.paths.push(series("/old/", 20, 0));
    h.redirects = vec![
        ("/old".to_owned(), "/a/".to_owned()),
        ("/old/".to_owned(), "/b/".to_owned()),
    ];
    assert_eq!(kinds(&judge(&h).unwrap()), []);
}

#[test]
fn only_an_entry_that_can_be_read_is_a_subject() {
    let mut h = history(vec![series("/search/", 1, 100)], vec![]);
    h.entries.clear();
    assert_eq!(kinds(&judge(&h).unwrap()), []);
}

#[test]
fn each_finding_carries_its_numbers_and_their_dates() {
    let h = history(
        vec![series("/up/", 10, 25), series("/down/", 20, 5)],
        vec![series("new.example", 0, 4)],
    );
    let report = judge(&h).unwrap();
    let number = |f: &Finding, metric, from: &str| {
        f.numbers
            .iter()
            .find(|n| n.metric == metric && n.from == day(from))
            .map(|n| (n.to, n.value))
    };
    let week = (day("2026-02-28"), "2026-02-22");
    let base = (day("2026-02-21"), "2026-01-25");
    let [up, down, new] = report.findings.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(number(up, Metric::Views, week.1), Some((week.0, 175.0)));
    assert_eq!(number(up, Metric::Median, week.1), Some((week.0, 25.0)));
    assert_eq!(number(up, Metric::Median, base.1), Some((base.0, 10.0)));
    assert_eq!(number(up, Metric::Change, week.1), Some((week.0, 150.0)));
    assert_eq!(number(down, Metric::Change, week.1), Some((week.0, -75.0)));
    assert_eq!(number(new, Metric::Views, week.1), Some((week.0, 28.0)));
    assert_eq!(
        number(new, Metric::DaysWithViews, week.1),
        Some((week.0, 7.0))
    );
}

#[test]
fn a_note_keeps_the_four_largest_of_a_kind_and_counts_the_rest() {
    let paths = (1..=6)
        .map(|n| series(&format!("/{n}/"), 10, 20 + n))
        .collect();
    let report = judge(&history(paths, vec![])).unwrap();
    let subjects: Vec<&str> = report.findings.iter().map(|f| f.subject.as_str()).collect();
    assert_eq!(subjects, ["/6/", "/5/", "/4/", "/3/"]);
    assert_eq!(report.more, [(Kind::Rising, 2)].into());
}

#[test]
fn the_edges_of_the_rules() {
    let of = |paths, referrers| kinds(&judge(&history(paths, referrers)).unwrap());
    // Rising: twice the median and 50 views in the week.
    assert_eq!(of(vec![series("/a/", 4, 8)], vec![]).len(), 1);
    assert_eq!(of(vec![series("/a/", 4, 7)], vec![]), []);
    assert_eq!(of(vec![series("/a/", 3, 7)], vec![]), []);
    assert_eq!(of(vec![series("/a/", 0, 40)], vec![]), []);
    // Falling: half the median, from 50 views a week.
    assert_eq!(of(vec![series("/a/", 8, 4)], vec![]).len(), 1);
    assert_eq!(of(vec![series("/a/", 8, 5)], vec![]), []);
    assert_eq!(of(vec![series("/a/", 7, 0)], vec![]), []);
    // One old spike is no fall: the usual day had no views to lose.
    let mut spike = series("/a/", 0, 0);
    spike.views[30] = 250;
    assert_eq!(of(vec![spike], vec![]), []);
    // New referrer: 20 views on 3 days of the week, none before, and a host.
    let host = |name: &str, week: [u64; 7]| {
        let mut s = series(name, 0, 0);
        s.views[DAYS - 7..].copy_from_slice(&week);
        s
    };
    assert_eq!(
        of(vec![], vec![host("a.example", [18, 1, 1, 0, 0, 0, 0])]).len(),
        1
    );
    assert_eq!(
        of(vec![], vec![host("a.example", [17, 1, 1, 0, 0, 0, 0])]),
        []
    );
    assert_eq!(
        of(vec![], vec![host("a.example", [19, 1, 0, 0, 0, 0, 0])]),
        []
    );
    assert_eq!(of(vec![], vec![host("", [20, 20, 20, 0, 0, 0, 0])]), []);
    let mut known = host("a.example", [20, 20, 20, 0, 0, 0, 0]);
    known.views[0] = 1;
    assert_eq!(of(vec![], vec![known]), []);
}
