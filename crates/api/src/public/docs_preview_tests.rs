//! [`access`] for each credential and [`cookie`] parsing.

use axum::http::{header, HeaderMap, HeaderValue};
use vyasa_core::docs_bundles::{preview, Resolve};

use super::{access, cookie, one_channel, Access, COOKIE};

const SECRET: &[u8] = b"a site's private token secret";
const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const NOW: i64 = 1_000_000;

fn token_for(id: &str) -> (String, i64) {
    preview::mint(id, SECRET, NOW, preview::TOKEN_TTL_SECS).expect("minted")
}

#[test]
fn a_query_token_opens_its_bundle_and_is_set_as_the_cookie() {
    let (t, exp) = token_for(ID);
    assert_eq!(
        access(SECRET, ID, NOW, Some(&t), false, None),
        Access::Token(t.clone(), exp)
    );
}

#[test]
fn a_bad_query_token_is_refused_whatever_else_is_held() {
    let other = ID.replace('0', "e");
    let (t, _) = token_for(&other);
    assert_eq!(
        access(SECRET, ID, NOW, Some(&t), true, None),
        Access::BadToken
    );
    let (good, exp) = token_for(ID);
    assert_eq!(
        access(SECRET, ID, exp + 1, Some(&good), true, Some(&good)),
        Access::BadToken,
        "expired"
    );
    assert_eq!(
        access(SECRET, ID, NOW, Some(""), true, None),
        Access::BadToken
    );
}

#[test]
fn a_publisher_or_a_valid_cookie_opens_without_a_query_token() {
    let (t, exp) = token_for(ID);
    assert_eq!(access(SECRET, ID, NOW, None, true, None), Access::Open);
    assert_eq!(access(SECRET, ID, NOW, None, false, Some(&t)), Access::Open);
    assert_eq!(
        access(SECRET, ID, exp + 1, None, false, Some(&t)),
        Access::Closed,
        "expired cookie"
    );
    let (other, _) = token_for(&ID.replace('1', "d"));
    assert_eq!(
        access(SECRET, ID, NOW, None, false, Some(&other)),
        Access::Closed,
        "other bundle's cookie"
    );
    assert_eq!(access(SECRET, ID, NOW, None, false, None), Access::Closed);
}

#[test]
fn the_cookie_is_read_from_any_cookie_header() {
    let mut h = HeaderMap::new();
    assert_eq!(cookie(&h, COOKIE), None);
    h.append(
        header::COOKIE,
        HeaderValue::from_static("a=1; vy_session=s"),
    );
    h.append(
        header::COOKIE,
        HeaderValue::from_static("x=y;  vy_docs_preview=abc.def ; z=1"),
    );
    assert_eq!(cookie(&h, COOKIE), Some("abc.def"));
    assert_eq!(cookie(&h, "vy_docs"), None, "a prefix is not the name");
}

#[test]
fn the_preview_map_is_the_bundle_as_the_only_latest_channel() {
    let map = one_channel("engine", "0-3", "0.3", ID);
    assert!(matches!(
        map.resolve("engine", "0-3"),
        Resolve::Active { bundle_id, .. } if bundle_id == ID
    ));
    assert_eq!(map.channels("engine").len(), 1);
    assert!(map.channels("engine")[0].latest);
}
