//! The preview of a bundle before it serves a channel (docs bundles stage 2b, step 3; design section 5, step 3).
//!
//! A bundle is shown at `/docs/_preview/<bundle_id>/…` to an administrator's session or to the holder of a preview
//! token: an HMAC over `docs-preview:<bundle_id>:<expiry>` with the site's private token secret, good for one bundle
//! and [`TOKEN_TTL_SECS`]. The checker crawls the preview with it, never with a session cookie.
//!
//! A bundle's pages link to their channel's address (`/docs/<product>/<slug>/…`), which the builder bakes in;
//! [`rebase`] points those links at the preview, so a crawl of the preview stays inside the bundle.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use vyasa_common::AppError;

type HmacSha256 = Hmac<Sha256>;

/// How long a preview token is good for: one check run, with room to spare.
pub const TOKEN_TTL_SECS: i64 = 60 * 60;

/// The bundle states a preview shows: verified ones (their HTML passed the site's policy) and later. `uploaded`
/// HTML is not checked yet and `refused` HTML failed, so neither is ever served.
pub const PREVIEWABLE: [&str; 4] = ["verified", "checked", "failed", "active"];

const PREFIX: &str = "docs-preview";

/// The preview address of `path` in `bundle_id`: `/docs/_preview/<bundle_id>` or `/docs/_preview/<bundle_id>/<path>`.
#[must_use]
pub fn address(bundle_id: &str, path: &str) -> String {
    if path.is_empty() {
        format!("/docs/_preview/{bundle_id}")
    } else {
        format!("/docs/_preview/{bundle_id}/{path}")
    }
}

/// A token for the preview of `bundle_id`, good until `now + ttl_secs` (unix seconds). Returns the token and its expiry.
///
/// # Errors
/// Internal when the secret cannot key an HMAC (it always can).
pub fn mint(
    bundle_id: &str,
    secret: &[u8],
    now: i64,
    ttl_secs: i64,
) -> Result<(String, i64), AppError> {
    let exp = now.saturating_add(ttl_secs);
    let payload = format!("{PREFIX}:{bundle_id}:{exp}");
    let sig = mac(secret, payload.as_bytes())?.finalize().into_bytes();
    Ok((
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(payload.as_bytes()),
            URL_SAFE_NO_PAD.encode(sig)
        ),
        exp,
    ))
}

/// Checks that `token` opens the preview of `bundle_id` at `now` (unix seconds), and returns its expiry. The
/// signature is checked (in constant time) before anything in the payload is trusted.
///
/// # Errors
/// An auth error for a malformed, forged, expired or other-bundle token; internal when the secret cannot key an HMAC.
pub fn verify(token: &str, secret: &[u8], bundle_id: &str, now: i64) -> Result<i64, AppError> {
    let bad = || AppError::auth("invalid docs preview token");
    let (payload_b64, sig_b64) = token.split_once('.').ok_or_else(bad)?;
    let payload = URL_SAFE_NO_PAD.decode(payload_b64).map_err(|_| bad())?;
    let sig = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| bad())?;
    mac(secret, &payload)?
        .verify_slice(&sig)
        .map_err(|_| bad())?;
    let payload = String::from_utf8(payload).map_err(|_| bad())?;
    let rest = payload
        .strip_prefix(PREFIX)
        .and_then(|r| r.strip_prefix(':'))
        .ok_or_else(bad)?;
    let (id, exp) = rest.rsplit_once(':').ok_or_else(bad)?;
    if id != bundle_id {
        return Err(AppError::auth("docs preview token is for another bundle"));
    }
    let exp: i64 = exp.parse().map_err(|_| bad())?;
    if now > exp {
        return Err(AppError::auth("docs preview token expired"));
    }
    Ok(exp)
}

fn mac(secret: &[u8], payload: &[u8]) -> Result<HmacSha256, AppError> {
    let mut mac = HmacSha256::new_from_slice(secret)
        .map_err(|e| AppError::internal_msg(format!("hmac init failed: {e}")))?;
    mac.update(payload);
    Ok(mac)
}

/// `html` with every attribute value of its elements that is the channel address `/docs/<product>/<slug>`, or starts
/// with it followed by `/`, `#` or `?`, moved below `to` (`/docs/_preview/<bundle_id>`). Other versions, other
/// products, longer slugs (`0-30` for `0-3`) and text (prose or a code example that quotes the address) are left
/// alone.
#[must_use]
pub fn rebase(html: &str, product: &str, slug: &str, to: &str) -> String {
    let from = format!("/docs/{product}/{slug}");
    let mut out = String::with_capacity(html.len());
    let mut done = 0;
    for a in super::html::attributes(html) {
        let Some(after) = a.value.strip_prefix(&from) else {
            continue;
        };
        if after.is_empty() || after.starts_with(['/', '#', '?']) {
            out.push_str(&html[done..a.at]);
            out.push_str(to);
            done = a.at + from.len();
        }
    }
    out.push_str(&html[done..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"a site's private token secret";
    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_token_opens_its_bundle_until_it_expires() {
        let (token, exp) = mint(ID, SECRET, 1_000, TOKEN_TTL_SECS).expect("minted");
        assert_eq!(exp, 1_000 + TOKEN_TTL_SECS);
        assert_eq!(verify(&token, SECRET, ID, 1_000).expect("open"), exp);
        assert_eq!(verify(&token, SECRET, ID, exp).expect("last second"), exp);
        assert!(verify(&token, SECRET, ID, exp + 1).is_err(), "expired");
    }

    #[test]
    fn a_token_opens_no_other_bundle_and_no_forgery() {
        let (token, _) = mint(ID, SECRET, 1_000, TOKEN_TTL_SECS).expect("minted");
        let other = ID.replace('0', "f");
        assert!(
            verify(&token, SECRET, &other, 1_000).is_err(),
            "other bundle"
        );
        assert!(
            verify(&token, b"another secret", ID, 1_000).is_err(),
            "other secret"
        );
        // A payload for another bundle under the first token's signature.
        let (_, sig) = token.split_once('.').expect("two parts");
        let forged = format!(
            "{}.{sig}",
            URL_SAFE_NO_PAD.encode(format!("{PREFIX}:{other}:{}", 1_000 + TOKEN_TTL_SECS))
        );
        assert!(verify(&forged, SECRET, &other, 1_000).is_err(), "forged");
        for junk in ["", ".", "x", "x.y", "a.b.c"] {
            assert!(verify(junk, SECRET, ID, 1_000).is_err(), "{junk:?}");
        }
    }

    #[test]
    fn a_post_preview_token_is_not_a_docs_preview_token() {
        // Same secret, same HMAC, another prefix: the post token must not open a bundle.
        let payload = format!("preview:{ID}:{}", 1_000 + TOKEN_TTL_SECS);
        let sig = mac(SECRET, payload.as_bytes())
            .expect("mac")
            .finalize()
            .into_bytes();
        let token = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(payload),
            URL_SAFE_NO_PAD.encode(sig)
        );
        assert!(verify(&token, SECRET, ID, 1_000).is_err());
    }

    #[test]
    fn rebase_moves_the_channel_links_and_nothing_else() {
        let html = r#"<a href="/docs/engine/0-3">r</a><a href="/docs/engine/0-3/guides/install#x">i</a>
<a href="/docs/engine/0-3/guides?a=1">q</a><a href="/docs/engine/0-3#top">t</a><img src="/docs/engine/0-3/_assets/ab.png">
<a href="/docs/engine/0-30/x">longer</a><a href="/docs/engine/0-2/old">older</a><a href="/docs/platform/0-3/x">p</a>
<a href="https://example.com/docs/engine/0-3/x">e</a>/docs/engine/0-3/plain text
<p>Use "/docs/engine/0-3/guides".</p><a href="/docs/engine/0-3/guides">g</a>"#;
        let to = address(ID, "");
        let got = rebase(html, "engine", "0-3", &to);
        let want = format!(
            r#"<a href="{to}">r</a><a href="{to}/guides/install#x">i</a>
<a href="{to}/guides?a=1">q</a><a href="{to}#top">t</a><img src="{to}/_assets/ab.png">
<a href="/docs/engine/0-30/x">longer</a><a href="/docs/engine/0-2/old">older</a><a href="/docs/platform/0-3/x">p</a>
<a href="https://example.com/docs/engine/0-3/x">e</a>/docs/engine/0-3/plain text
<p>Use "/docs/engine/0-3/guides".</p><a href="{to}/guides">g</a>"#
        );
        assert_eq!(got, want);
    }

    #[test]
    fn preview_addresses() {
        assert_eq!(address(ID, ""), format!("/docs/_preview/{ID}"));
        assert_eq!(address(ID, "a/b"), format!("/docs/_preview/{ID}/a/b"));
    }
}
