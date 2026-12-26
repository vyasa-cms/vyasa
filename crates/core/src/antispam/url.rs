//! One address per page: the canonical form of a submitted link and its hash,
//! which is what "this link is already here" compares.

use sha2::{Digest as _, Sha256};
use url::Url;

/// Longest address accepted, before and after canonicalisation.
pub const MAX_URL_CHARS: usize = 2048;

/// Query parameters that say where a visitor came from, not which page it is.
/// Compared in lowercase; `utm_*` and `mc_*` are matched by prefix.
const TRACKING: [&str; 6] = ["fbclid", "gclid", "ref", "igshid", "s", "si"];
const TRACKING_PREFIXES: [&str; 2] = ["utm_", "mc_"];

/// A canonical address and its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalUrl {
    url: String,
    hash: String,
}

impl CanonicalUrl {
    /// The address.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// SHA-256 of the address, lowercase hex.
    #[must_use]
    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// The address and the hash.
    #[must_use]
    pub fn into_parts(self) -> (String, String) {
        (self.url, self.hash)
    }
}

/// The canonical form of `raw`, or `None` when it is not an http(s) address,
/// names a user, or is longer than [`MAX_URL_CHARS`].
///
/// The fragment, a default port and tracking parameters go; the other
/// parameters keep their order and spelling. An arXiv paper gets one address,
/// `https://arxiv.org/abs/{id}`, whichever host, PDF link or version the link
/// used: the abstract page always shows the newest version, and two versions
/// are one paper.
///
/// This says nothing about whether the server may open the address.
#[must_use]
pub fn canonicalize(raw: &str) -> Option<CanonicalUrl> {
    let raw = raw.trim();
    if raw.chars().count() > MAX_URL_CHARS {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let canonical = if let Some(id) = arxiv_id(&url) {
        format!("https://arxiv.org/abs/{id}")
    } else {
        url.set_fragment(None);
        let kept = url.query().map(|query| {
            query
                .split('&')
                .filter(|pair| !pair.is_empty() && !is_tracking(pair))
                .collect::<Vec<_>>()
                .join("&")
        });
        url.set_query(kept.as_deref().filter(|query| !query.is_empty()));
        url.into()
    };
    // Percent-encoding can lengthen an address.
    if canonical.chars().count() > MAX_URL_CHARS {
        return None;
    }
    let hash = hex::encode(Sha256::digest(canonical.as_bytes()));
    Some(CanonicalUrl {
        url: canonical,
        hash,
    })
}

fn is_tracking(pair: &str) -> bool {
    url::form_urlencoded::parse(pair.as_bytes())
        .next()
        .is_some_and(|(key, _)| {
            let key = key.to_lowercase();
            TRACKING.contains(&key.as_str()) || TRACKING_PREFIXES.iter().any(|p| key.starts_with(p))
        })
}

/// The paper id, without its version, of an arXiv abstract or PDF address.
fn arxiv_id(url: &Url) -> Option<&str> {
    if !matches!(
        url.host_str()?,
        "arxiv.org" | "www.arxiv.org" | "export.arxiv.org"
    ) {
        return None;
    }
    let path = url.path();
    let id = path
        .strip_prefix("/pdf/")
        .or_else(|| path.strip_prefix("/abs/"))?;
    let id = id.strip_suffix('/').unwrap_or(id);
    let id = id.strip_suffix(".pdf").unwrap_or(id);
    let id = match id.rsplit_once('v') {
        Some((paper, version)) if is_digits(version, 1..=3) => paper,
        _ => id,
    };
    is_arxiv_id(id).then_some(id)
}

/// `2412.01234` (since 2007) or `math.GT/0309136`, `hep-th/9901001` (before).
fn is_arxiv_id(id: &str) -> bool {
    if let Some((archive, number)) = id.split_once('/') {
        return is_digits(number, 7..=7)
            && archive.starts_with(|c: char| c.is_ascii_lowercase())
            && archive
                .chars()
                .all(|c| c.is_ascii_alphabetic() || matches!(c, '-' | '.'));
    }
    id.split_once('.')
        .is_some_and(|(month, number)| is_digits(month, 4..=4) && is_digits(number, 4..=5))
}

fn is_digits(text: &str, len: std::ops::RangeInclusive<usize>) -> bool {
    len.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canon(raw: &str) -> String {
        canonicalize(raw).expect(raw).url().to_owned()
    }

    #[test]
    fn noise_goes_and_the_rest_stays() {
        for (raw, want) in [
            ("https://Example.com", "https://example.com/"),
            ("  https://example.com:443/a#top ", "https://example.com/a"),
            ("http://example.com:80/a", "http://example.com/a"),
            ("https://example.com:8443/a", "https://example.com:8443/a"),
            (
                "https://example.com/a?utm_source=x&id=7&UTM_Medium=y&fbclid=1",
                "https://example.com/a?id=7",
            ),
            (
                "https://example.com/a?gclid=1&ref=hn&mc_cid=2&igshid=3&s=20&si=4",
                "https://example.com/a",
            ),
            ("https://example.com/a?&", "https://example.com/a"),
            // An encoded key is the same key.
            (
                "https://example.com/a?%75tm_source=x",
                "https://example.com/a",
            ),
            // Order, encoding and repeated keys can matter to the page.
            (
                "https://example.com/a?b=%2F&a=1+2&b=2&reference=1&size=2",
                "https://example.com/a?b=%2F&a=1+2&b=2&reference=1&size=2",
            ),
        ] {
            assert_eq!(canon(raw), want, "{raw}");
        }
    }

    #[test]
    fn an_arxiv_paper_has_one_address() {
        for raw in [
            "https://arxiv.org/pdf/2412.01234.pdf",
            "https://arxiv.org/pdf/2412.01234",
            "http://arxiv.org/abs/2412.01234v3",
            "https://www.arxiv.org/pdf/2412.01234v12.pdf#page=3",
            "https://export.arxiv.org/abs/2412.01234?context=cs.CL",
            "https://arxiv.org/abs/2412.01234/",
        ] {
            assert_eq!(canon(raw), "https://arxiv.org/abs/2412.01234", "{raw}");
        }
        assert_eq!(
            canon("http://arxiv.org/pdf/hep-th/9901001v2"),
            "https://arxiv.org/abs/hep-th/9901001"
        );
        assert_eq!(
            canon("https://arxiv.org/abs/math.GT/0309136"),
            "https://arxiv.org/abs/math.GT/0309136"
        );
        // Not a paper, or not arXiv: left alone.
        for raw in [
            "https://arxiv.org/list/cs.CL/recent",
            "https://arxiv.org/abs/24.1",
            "https://notarxiv.org/pdf/2412.01234.pdf",
        ] {
            assert_eq!(canon(raw), raw);
        }
    }

    #[test]
    fn what_is_not_a_web_address_is_refused() {
        for raw in [
            "",
            "example.com/a",
            "/relative",
            "javascript:alert(1)",
            "ftp://example.com/a",
            "data:text/html,x",
            "https://user@example.com/",
            "https://user:pw@example.com/",
        ] {
            assert_eq!(canonicalize(raw), None, "{raw}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_CHARS));
        assert_eq!(canonicalize(&long), None);
        // Short enough as typed, too long once encoded.
        let grows = format!("https://example.com/{}", "é".repeat(1000));
        assert_eq!(canonicalize(&grows), None);
    }

    #[test]
    fn canonical_is_stable_and_the_hash_follows_the_address() {
        let first = canonicalize("https://example.com/a?utm_id=1&x=1#f").expect("url");
        let again = canonicalize(first.url()).expect("url");
        assert_eq!(first, again);
        assert_eq!(first.hash().len(), 64);
        assert_ne!(
            first.hash(),
            canonicalize("https://example.com/a?x=2")
                .expect("url")
                .hash()
        );
        assert_eq!(
            canonicalize("https://example.com/").expect("url").hash(),
            hex::encode(Sha256::digest(b"https://example.com/"))
        );
    }
}
