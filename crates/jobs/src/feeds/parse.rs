//! A fetched feed to suggestions. Pure: no I/O, no database.

use chrono::{DateTime, TimeDelta, Utc};
use feed_rs::model::{Entry, Link};
use url::Url;
use vyasa_core::antispam::{canonicalize, CanonicalUrl};
use vyasa_db::repo::NewFeedSuggestion;

use super::text::clean;
use super::FeedKind;
use crate::net_guard;

/// Older entries are not news: a feed's archive stays out of the queue.
const MAX_AGE: TimeDelta = TimeDelta::days(30);
/// Most entries taken from one answer, newest first. The rest are left out for
/// good: this bounds what one feed can put before the moderators.
const MAX_ITEMS: usize = 100;

/// Column limits of `newsroom_feed_suggestions`, in characters.
const TITLE_CHARS: usize = 300;
const SUMMARY_CHARS: usize = 1000;
const AUTHOR_CHARS: usize = 200;

/// The suggestions in `body`, newest first, undated entries last. `address`
/// is where the body came from; relative links resolve against it.
///
/// Entries without a title or without a public http(s) link are skipped.
///
/// # Errors
/// A message when the body is no feed, or is arXiv's error answer (which
/// comes as a feed with one entry).
pub(super) fn suggestions(
    kind: FeedKind,
    address: &Url,
    body: &[u8],
    now: DateTime<Utc>,
) -> Result<Vec<NewFeedSuggestion>, String> {
    let feed = feed_rs::parser::Builder::new()
        .base_uri(Some(address.as_str()))
        .build()
        .parse(body)
        .map_err(|e| format!("not a readable feed: {e}"))?;
    if kind == FeedKind::Arxiv {
        if let Some(error) = feed
            .entries
            .iter()
            .find(|entry| entry.id.contains("arxiv.org/api/errors"))
        {
            let reason = error.summary.as_ref().map_or("", |text| &text.content);
            return Err(format!("arXiv refused the query: {}", clean(reason, 200)));
        }
    }
    let prefix = match kind {
        FeedKind::GithubReleases => repository(address).map(|repo| format!("{repo}: ")),
        FeedKind::Feed | FeedKind::Arxiv => None,
    };
    let oldest = now - MAX_AGE;
    let mut items: Vec<_> = feed
        .entries
        .iter()
        .filter_map(|entry| suggestion(kind, address, prefix.as_deref().unwrap_or(""), entry, now))
        .filter(|item| item.published_at.is_none_or(|date| date >= oldest))
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse(item.published_at));
    items.truncate(MAX_ITEMS);
    Ok(items)
}

fn suggestion(
    kind: FeedKind,
    base: &Url,
    prefix: &str,
    entry: &Entry,
    now: DateTime<Utc>,
) -> Option<NewFeedSuggestion> {
    let (canonical_url, canonical_url_hash) = address(kind, base, entry)?.into_parts();
    let title = &entry.title.as_ref()?.content;
    if clean(title, TITLE_CHARS).is_empty() {
        return None;
    }
    let summary = entry
        .summary
        .as_ref()
        .map(|text| text.content.as_str())
        .or_else(|| entry.content.as_ref()?.body.as_deref())
        .unwrap_or("");
    let authors: Vec<_> = entry
        .authors
        .iter()
        .filter_map(|person| person.name.as_deref())
        .collect();
    // A date in the future is a mistake or a trick to stay on top.
    let published_at = entry
        .published
        .as_ref()
        .or(entry.updated.as_ref())
        .and_then(|date| DateTime::from_timestamp(date.timestamp().as_second(), 0))
        .filter(|date| *date <= now);
    Some(NewFeedSuggestion {
        id: vyasa_common::ids::next_id_i64(),
        canonical_url,
        canonical_url_hash,
        // The raw title: text cleaned twice would lose what it spells out.
        title: clean(&format!("{prefix}{title}"), TITLE_CHARS),
        summary: clean(summary, SUMMARY_CHARS),
        author: clean(&authors.join(", "), AUTHOR_CHARS),
        published_at,
    })
}

/// The page an entry is about: its `alternate` link, else its first link,
/// else its id when that is an address. Links may be relative to `base`: the
/// parser resolves those of XML feeds, but not those of a JSON feed.
fn address(kind: FeedKind, base: &Url, entry: &Entry) -> Option<CanonicalUrl> {
    let is_page = |link: &&Link| matches!(link.rel.as_deref(), None | Some("alternate"));
    entry
        .links
        .iter()
        .filter(is_page)
        .chain(entry.links.iter().filter(|link| !is_page(link)))
        // An empty link would resolve to the feed itself.
        .filter(|link| !link.href.trim().is_empty())
        .filter_map(|link| base.join(&link.href).ok())
        .map(String::from)
        .chain([entry.id.clone()])
        .find_map(|href| {
            let canonical = canonicalize(&href)?;
            let public = Url::parse(canonical.url()).is_ok_and(|url| net_guard::url_allowed(&url));
            let expected =
                kind != FeedKind::Arxiv || canonical.url().starts_with("https://arxiv.org/abs/");
            (public && expected).then_some(canonical)
        })
}

/// `owner/repo` of a repository's releases feed.
fn repository(address: &Url) -> Option<String> {
    let mut parts = address.path_segments()?;
    let (owner, repo) = (parts.next()?, parts.next()?);
    Some(format!("{owner}/{repo}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-20T12:00:00Z".parse().expect("date")
    }

    fn parse(kind: FeedKind, address: &str, body: &str) -> Vec<NewFeedSuggestion> {
        let address = Url::parse(address).expect("address");
        suggestions(kind, &address, body.as_bytes(), now()).expect("feed")
    }

    fn rss(items: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>T</title>\
             <link>https://example.com/</link><description>D</description>{items}</channel></rss>"
        )
    }

    #[test]
    fn rss_items_become_plain_text_with_canonical_links() {
        let items = parse(
            FeedKind::Feed,
            "https://example.com/feed.xml",
            &rss(
                "<item><title>Q&amp;amp;A: &lt;b&gt;new&lt;/b&gt; model</title>\
                  <link>https://Example.com/a?utm_source=rss&amp;id=1#top</link>\
                  <description>&lt;p&gt;One&lt;/p&gt;&lt;p&gt;Two&lt;/p&gt;</description>\
                  <pubDate>Sat, 19 Dec 2026 10:00:00 +0000</pubDate></item>",
            ),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].canonical_url, "https://example.com/a?id=1");
        assert_eq!(items[0].title, "Q&A: new model");
        assert_eq!(items[0].summary, "One Two");
        assert_eq!(
            items[0].published_at,
            Some("2026-12-19T10:00:00Z".parse().expect("date"))
        );
    }

    #[test]
    fn unusable_entries_are_skipped() {
        let items = parse(
            FeedKind::Feed,
            "https://example.com/feed.xml",
            &rss("<item><title>No link</title></item>\
                  <item><link>https://example.com/no-title</link></item>\
                  <item><title>&lt;b&gt; &lt;/b&gt;</title><link>https://example.com/blank</link></item>\
                  <item><title>Script</title><link>javascript:alert(1)</link></item>\
                  <item><title>Inside</title><link>http://10.0.0.1/admin</link></item>\
                  <item><title>Good</title><link>https://example.com/good</link></item>"),
        );
        let titles: Vec<_> = items.iter().map(|item| item.title.as_str()).collect();
        assert_eq!(titles, ["Good"]);
    }

    #[test]
    fn a_title_that_spells_out_markup_keeps_it() {
        let item =
            "<item><title>&amp;lt;b&amp;gt;</title><link>https://example.com/b</link></item>";
        let items = parse(FeedKind::Feed, "https://example.com/feed.xml", &rss(item));
        assert_eq!(items[0].title, "<b>");
    }

    #[test]
    fn json_feed_links_may_be_relative() {
        let items = parse(
            FeedKind::Feed,
            "https://example.com/blog/feed.json",
            r#"{"version": "https://jsonfeed.org/version/1.1", "title": "T", "items": [
                {"id": "1", "title": "Root", "content_text": "x", "url": "/posts/a"},
                {"id": "2", "title": "Beside", "content_text": "x", "url": "b"},
                {"id": "3", "title": "Full", "content_text": "x", "url": "https://example.org/c"},
                {"id": "4", "title": "Empty", "content_text": "x", "url": ""},
                {"id": "5", "title": "None", "content_text": "x"}]}"#,
        );
        let links: Vec<_> = items
            .iter()
            .map(|item| item.canonical_url.as_str())
            .collect();
        assert_eq!(
            links,
            [
                "https://example.com/posts/a",
                "https://example.com/blog/b",
                "https://example.org/c"
            ]
        );
    }

    #[test]
    fn dates_order_the_items_and_the_archive_stays_out() {
        let item = |name: &str, date: &str| {
            let date = if date.is_empty() {
                String::new()
            } else {
                format!("<pubDate>{date}</pubDate>")
            };
            format!(
                "<item><title>{name}</title><link>https://example.com/{name}</link>{date}</item>"
            )
        };
        let feed = rss(&[
            item("undated", ""),
            item("older", "Tue, 01 Dec 2026 00:00:00 +0000"),
            item("archive", "Sun, 01 Nov 2026 00:00:00 +0000"),
            item("newer", "Sat, 19 Dec 2026 00:00:00 +0000"),
            item("future", "Wed, 01 Dec 2027 00:00:00 +0000"),
        ]
        .concat());
        let items = parse(FeedKind::Feed, "https://example.com/feed.xml", &feed);
        let titles: Vec<_> = items.iter().map(|item| item.title.as_str()).collect();
        assert_eq!(titles, ["newer", "older", "undated", "future"]);
        assert_eq!(items[3].published_at, None);
    }

    #[test]
    fn one_answer_brings_at_most_a_hundred() {
        let many: Vec<_> = (0..150)
            .map(|n| {
                format!("<item><title>t{n}</title><link>https://example.com/{n}</link></item>")
            })
            .collect();
        let feed = rss(&many.concat());
        let items = parse(FeedKind::Feed, "https://example.com/feed.xml", &feed);
        assert_eq!(items.len(), MAX_ITEMS);
    }

    #[test]
    fn arxiv_entries_are_papers_and_an_error_answer_is_an_error() {
        let feed = |entry: &str| {
            format!(
                "<?xml version=\"1.0\"?><feed xmlns=\"http://www.w3.org/2005/Atom\">\
                 <title>arXiv Query</title><id>http://arxiv.org/api/x</id>\
                 <updated>2026-12-20T00:00:00Z</updated><entry>{entry}</entry></feed>"
            )
        };
        let address = "https://export.arxiv.org/api/query?search_query=cat:cs.CL";
        let items = parse(
            FeedKind::Arxiv,
            address,
            &feed(
                "<id>http://arxiv.org/abs/2612.01234v2</id><title>A paper\n  in two lines</title>\
                 <summary>  We show $a &lt; b$. </summary>\
                 <updated>2026-12-18T00:00:00Z</updated><published>2026-12-17T00:00:00Z</published>\
                 <author><name>A. One</name></author><author><name>B. Two</name></author>\
                 <link href=\"http://dx.doi.org/10.1/x\" rel=\"related\"/>\
                 <link href=\"http://arxiv.org/abs/2612.01234v2\" rel=\"alternate\" type=\"text/html\"/>",
            ),
        );
        assert_eq!(items[0].canonical_url, "https://arxiv.org/abs/2612.01234");
        assert_eq!(items[0].title, "A paper in two lines");
        assert_eq!(items[0].summary, "We show $a < b$.");
        assert_eq!(items[0].author, "A. One, B. Two");

        let error = feed(
            "<id>http://arxiv.org/api/errors#bad</id><title>Error</title>\
             <summary>incorrect id format</summary><updated>2026-12-20T00:00:00Z</updated>",
        );
        let refused = suggestions(
            FeedKind::Arxiv,
            &Url::parse(address).expect("address"),
            error.as_bytes(),
            now(),
        );
        assert_eq!(
            refused,
            Err("arXiv refused the query: incorrect id format".to_owned())
        );
    }

    #[test]
    fn a_release_names_its_repository() {
        let items = parse(
            FeedKind::GithubReleases,
            "https://github.com/example/tool/releases.atom",
            "<?xml version=\"1.0\"?><feed xmlns=\"http://www.w3.org/2005/Atom\">\
             <id>tag:github.com,2008:x</id><title>Release notes</title>\
             <updated>2026-12-19T00:00:00Z</updated>\
             <entry><id>tag:github.com,2008:Repository/1/v1.2.0</id>\
             <updated>2026-12-19T00:00:00Z</updated>\
             <link rel=\"alternate\" type=\"text/html\" href=\"/example/tool/releases/tag/v1.2.0\"/>\
             <title>v1.2.0</title><content type=\"html\">&lt;p&gt;Faster.&lt;/p&gt;</content>\
             <author><name>maintainer</name></author></entry></feed>",
        );
        assert_eq!(items[0].title, "example/tool: v1.2.0");
        assert_eq!(
            items[0].canonical_url,
            "https://github.com/example/tool/releases/tag/v1.2.0"
        );
        assert_eq!(items[0].summary, "Faster.");
    }

    #[test]
    fn what_is_no_feed_is_an_error_and_deep_nesting_is_survived() {
        let address = Url::parse("https://example.com/feed.xml").expect("address");
        for body in ["", "<html><body>hi</body></html>", "{\"a\":1}", "\u{0}"] {
            assert!(
                suggestions(FeedKind::Feed, &address, body.as_bytes(), now()).is_err(),
                "{body:?}"
            );
        }
        // A stack overflow would end the whole process, and this test with it.
        // The stack is the one tokio gives its blocking threads.
        let atom = |inner: String| {
            format!("<feed xmlns=\"http://www.w3.org/2005/Atom\"><entry>{inner}</entry></feed>")
        };
        let deep = [
            rss(&format!(
                "<item><title>x</title><description>{}</description></item>",
                "<a>".repeat(500_000)
            )),
            rss(&"<item>".repeat(300_000)),
            atom("<entry>".repeat(250_000)),
            atom(format!(
                "<content type=\"xhtml\">{}</content>",
                "<div>".repeat(350_000)
            )),
            format!("{{\"version\":{}", "[".repeat(1_900_000)),
        ];
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                for body in deep {
                    let _ = suggestions(FeedKind::Feed, &address, body.as_bytes(), now());
                }
            })
            .expect("thread")
            .join()
            .expect("no panic");
    }
}
