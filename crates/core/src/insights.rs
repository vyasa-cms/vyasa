//! What a weekly traffic note is about: fixed rules over the views of the
//! last 56 complete days. No model and no database.
//!
//! A path is **rising** when the median day of its last 7 is at least twice
//! the median day of the 28 before and the 7 reach 50 views, **falling** when
//! it is at most half and those 28 days held 200 views or more. A referring
//! host is **new** when it sent 20 views on 3 days or more of the last 7 and
//! none in the 7 weeks before.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};

/// Complete days a note reads; the newest is yesterday.
pub const DAYS: usize = 56;
/// Findings of one kind a note keeps, the largest first.
pub const PER_KIND: usize = 4;
/// How old the oldest recorded day must be before anything is judged.
const JUDGED_FROM: i64 = 35;

const WEEK: Range<usize> = 49..DAYS;
const BASELINE: Range<usize> = 21..49;
const BEFORE: Range<usize> = 0..49;

const RISING_VIEWS: u64 = 50;
const FALLING_VIEWS: u64 = 4 * 50;
const NEW_REFERRER_VIEWS: u64 = 20;
const NEW_REFERRER_DAYS: usize = 3;

/// Whether the oldest recorded day is old enough for a note on `today`.
#[must_use]
pub fn long_enough(today: NaiveDate, oldest: Option<NaiveDate>) -> bool {
    oldest.is_some_and(|day| today.signed_duration_since(day).num_days() >= JUDGED_FROM)
}

/// The views of one path or referring host, a number for each of the
/// [`DAYS`], oldest first. A day without a view is 0.
#[derive(Debug, Clone, Default)]
pub struct Series {
    /// The path, or the host.
    pub name: String,
    /// Views per day.
    pub views: Vec<u64>,
}

/// What the rules read.
#[derive(Debug, Clone)]
pub struct History {
    /// The day the note is made; it is not counted.
    pub today: NaiveDate,
    /// The oldest day the site has recorded a view on.
    pub oldest: Option<NaiveDate>,
    /// Paths of the entries a signed-out reader can open. Nothing else is a
    /// subject.
    pub entries: Vec<String>,
    /// Old address and where it leads now.
    pub redirects: Vec<(String, String)>,
    /// Views per path.
    pub paths: Vec<Series>,
    /// Views per referring host.
    pub referrers: Vec<Series>,
}

/// What a finding says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// An entry read at least twice as much as before.
    Rising,
    /// An entry read at most half as much as before.
    Falling,
    /// A host that did not send readers before.
    NewReferrer,
}

/// What a number counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Views in all.
    Views,
    /// Views of the median day.
    Median,
    /// The median against the one before, in whole per cent.
    Change,
    /// Days with at least one view.
    DaysWithViews,
}

/// One number of a finding and the days it is about, both included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Number {
    /// What it counts.
    pub metric: Metric,
    /// First day.
    pub from: NaiveDate,
    /// Last day.
    pub to: NaiveDate,
    /// The number.
    pub value: f64,
}

/// One thing worth telling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    /// What it says.
    pub kind: Kind,
    /// The entry's path, or the host.
    pub subject: String,
    /// The numbers it rests on.
    pub numbers: Vec<Number>,
}

/// What the rules found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// Grouped by kind, the largest first.
    pub findings: Vec<Finding>,
    /// How many more of a kind there were than the note keeps.
    pub more: BTreeMap<Kind, usize>,
    /// False while the history is too short to call a host new.
    pub new_referrers_judged: bool,
}

/// Judges a history; `None` while it is too short for any note.
#[must_use]
pub fn judge(history: &History) -> Option<Report> {
    let age = history
        .today
        .signed_duration_since(history.oldest?)
        .num_days();
    if !long_enough(history.today, history.oldest) {
        return None;
    }
    let new_referrers_judged = age >= i64::try_from(DAYS).unwrap_or(i64::MAX);
    // Each finding with its size, by which a kind is ordered and cut.
    let mut found = Vec::new();
    for (subject, views) in entry_series(history) {
        let (before, week) = (twice_median(&views, BASELINE), twice_median(&views, WEEK));
        let kind = if before > 0
            && week >= before.saturating_mul(2)
            && sum(&views, WEEK) >= RISING_VIEWS
        {
            Some((Kind::Rising, sum(&views, WEEK)))
        } else if before > 0
            && week.saturating_mul(2) <= before
            && sum(&views, BASELINE) >= FALLING_VIEWS
        {
            Some((Kind::Falling, sum(&views, BASELINE)))
        } else {
            None
        };
        if let Some((kind, size)) = kind {
            let mut numbers = vec![
                number(history.today, Metric::Views, WEEK, count(sum(&views, WEEK))),
                number(history.today, Metric::Median, WEEK, count(week) / 2.0),
                number(history.today, Metric::Median, BASELINE, count(before) / 2.0),
            ];
            if let Some(change) = change(before, week) {
                numbers.push(number(history.today, Metric::Change, WEEK, change));
            }
            found.push((
                size,
                Finding {
                    kind,
                    subject,
                    numbers,
                },
            ));
        }
    }
    for host in history.referrers.iter().filter(|_| new_referrers_judged) {
        let (views, in_week) = (sum(&host.views, WEEK), days_with_views(&host.views, WEEK));
        if !host.name.is_empty()
            && sum(&host.views, BEFORE) == 0
            && in_week >= NEW_REFERRER_DAYS
            && views >= NEW_REFERRER_VIEWS
        {
            let days = count(u64::try_from(in_week).unwrap_or(u64::MAX));
            let numbers = vec![
                number(history.today, Metric::Views, WEEK, count(views)),
                number(history.today, Metric::DaysWithViews, WEEK, days),
            ];
            let finding = Finding {
                kind: Kind::NewReferrer,
                subject: host.name.clone(),
                numbers,
            };
            found.push((views, finding));
        }
    }

    found.sort_by(|(a_size, a), (b_size, b)| {
        (a.kind, b_size, &a.subject).cmp(&(b.kind, a_size, &b.subject))
    });
    let mut kept: BTreeMap<Kind, usize> = BTreeMap::new();
    let mut more = BTreeMap::new();
    let mut findings = Vec::new();
    for (_, finding) in found {
        let of_kind = kept.entry(finding.kind).or_default();
        if *of_kind < PER_KIND {
            *of_kind += 1;
            findings.push(finding);
        } else {
            *more.entry(finding.kind).or_default() += 1;
        }
    }
    Some(Report {
        findings,
        more,
        new_referrers_judged,
    })
}

/// An address as a page: without query, fragment and closing slash.
fn page(address: &str) -> &str {
    let address = address.trim();
    let address = address.split(['?', '#']).next().unwrap_or_default();
    address.trim_end_matches('/')
}

/// The views of each entry, those of the addresses that lead to it included.
fn entry_series(history: &History) -> Vec<(String, Vec<u64>)> {
    let mut live = HashMap::new();
    for (index, path) in history.entries.iter().enumerate() {
        live.entry(page(path)).or_insert(index);
    }
    // By the address as written: public lookup tells `/a` from `/a/`.
    let moved: HashMap<&str, &str> = history
        .redirects
        .iter()
        .map(|(from, to)| (from.as_str(), to.as_str()))
        .collect();
    let mut totals = vec![vec![0_u64; DAYS]; history.entries.len()];
    for series in &history.paths {
        let Some(total) = owner(&series.name, &live, &moved).and_then(|i| totals.get_mut(i)) else {
            continue;
        };
        for (total, n) in total.iter_mut().zip(&series.views) {
            *total = total.saturating_add(*n);
        }
    }
    history.entries.iter().cloned().zip(totals).collect()
}

/// The entry an address is, or leads to. An old address that an entry uses
/// again is that entry's.
fn owner<'a>(
    mut address: &'a str,
    live: &HashMap<&str, usize>,
    moved: &HashMap<&'a str, &'a str>,
) -> Option<usize> {
    let mut seen = HashSet::new();
    loop {
        let bare = page(address);
        if let Some(index) = live.get(bare) {
            return Some(*index);
        }
        if !seen.insert(address) {
            return None;
        }
        // Without a redirect of its own, an address follows its other spelling.
        address = moved
            .get(address)
            .or_else(|| moved.get(bare))
            .or_else(|| moved.get(format!("{bare}/").as_str()))
            .copied()?;
    }
}

fn sum(views: &[u64], days: Range<usize>) -> u64 {
    views
        .get(days)
        .map_or(0, |w| w.iter().fold(0, |a, v| a.saturating_add(*v)))
}

fn days_with_views(views: &[u64], days: Range<usize>) -> usize {
    views
        .get(days)
        .map_or(0, |w| w.iter().filter(|v| **v > 0).count())
}

/// Twice the median day, so that a median ending in .5 stays whole.
fn twice_median(views: &[u64], days: Range<usize>) -> u64 {
    let mut window = views.get(days).map(<[u64]>::to_vec).unwrap_or_default();
    window.sort_unstable();
    let mid = window.len() / 2;
    let high = window.get(mid).copied().unwrap_or_default();
    let low = if window.len() % 2 == 1 {
        high
    } else {
        let below = mid.checked_sub(1).and_then(|i| window.get(i));
        below.copied().unwrap_or_default()
    };
    low.saturating_add(high)
}

/// Whole per cent from one median to another, rounded half away from zero;
/// none from nothing.
fn change(before: u64, now: u64) -> Option<f64> {
    (before > 0).then(|| ((count(now) - count(before)) * 100.0 / count(before)).round())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a view count is nowhere near 2^53"
)]
fn count(n: u64) -> f64 {
    n as f64
}

fn number(today: NaiveDate, metric: Metric, days: Range<usize>, value: f64) -> Number {
    // Day `DAYS - 1` of a series is yesterday.
    let date = |index: usize| {
        let ago = u64::try_from(DAYS.saturating_sub(index)).unwrap_or_default();
        today.checked_sub_days(Days::new(ago)).unwrap_or(today)
    };
    Number {
        metric,
        from: date(days.start),
        to: date(days.end.saturating_sub(1)),
        value,
    }
}
