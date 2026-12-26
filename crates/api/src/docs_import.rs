//! Fetching a docs bundle from its release URL for `vyasa docs import` (docs bundles stage 2b, step 1).
//!
//! The URL must be below a configured release prefix (`VYASA_DOCS_RELEASE_PREFIXES`); the fetch goes through the
//! guarded client (public addresses only, every redirect hop checked: a GitHub release asset redirects to its object
//! store), and the body is capped at [`MAX_ARCHIVE_BYTES`]. The hash, manifest, storage and row are
//! [`vyasa_core::docs_bundles::import`]'s.

use std::time::Duration;

use vyasa_common::AppError;
use vyasa_core::docs_bundles::import::{check_url, parse_sha256, MAX_ARCHIVE_BYTES};
use vyasa_core::docs_bundles::{import, Imported};
use vyasa_db::repo::DocsBundlesRepo;

use crate::net_guard::{guarded_builder, read_capped, BodyError};
use crate::state::AppState;

/// How long a whole download may take.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(600);
/// Redirect hops followed (a release asset redirects once, to its object store).
const MAX_REDIRECTS: usize = 5;

/// Fetches `url` with `client`, at most [`MAX_ARCHIVE_BYTES`].
///
/// # Errors
/// An external error when the request fails or does not answer 2xx; a too-large error past the cap.
pub async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, AppError> {
    let response =
        client.get(url).send().await.map_err(|e| {
            AppError::external("docs-release", format!("docs bundle fetch {url}: {e}"))
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::external(
            "docs-release",
            format!("docs bundle fetch {url}: HTTP {status}"),
        ));
    }
    read_capped(response, MAX_ARCHIVE_BYTES)
        .await
        .map_err(|e| match e {
            BodyError::TooLarge => AppError::too_large(format!(
                "docs bundle import refused: {url} is over {MAX_ARCHIVE_BYTES} bytes"
            )),
            BodyError::Transport(e) => {
                AppError::external("docs-release", format!("docs bundle fetch {url}: {e}"))
            }
        })
}

/// Held for the fetch of an import: see [`import_url`].
static FETCHING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Imports the bundle at `url`, whose archive must hash to `sha256`, into `state`'s storage and database.
///
/// # Errors
/// A validation error for a malformed hash, a URL off the release prefixes, an oversized body, a hash mismatch or a
/// bad manifest; the fetch, storage or database error otherwise.
pub async fn import_url(state: &AppState, url: &str, sha256: &str) -> Result<Imported, AppError> {
    parse_sha256(sha256)?;
    let url = check_url(url, &state.config.docs_release_prefixes)?;
    let parsed = url::Url::parse(url)
        .map_err(|e| AppError::validation(format!("docs bundle import refused: {url:?}: {e}")))?;
    if !crate::net_guard::url_allowed(&parsed) {
        return Err(AppError::validation(format!(
            "docs bundle import refused: {url:?} is not a public address"
        )));
    }
    // One fetch at a time per process: each holds up to MAX_ARCHIVE_BYTES in memory until it is hashed and stored.
    // The checks above run first, so a refused request never waits behind a running import.
    let _one_at_a_time = FETCHING
        .acquire()
        .await
        .map_err(|_| AppError::internal_msg("docs bundle import: the import gate closed"))?;
    let client = guarded_builder(MAX_REDIRECTS)
        .timeout(TIMEOUT)
        .user_agent("Vyasa-docs/1.0")
        .build()
        .map_err(|e| AppError::internal_msg(format!("docs bundle fetch client: {e}")))?;
    let archive = download(&client, url).await?;
    let repo = DocsBundlesRepo::new(state.pool.clone());
    import(archive, sha256, state.media_storage.as_ref(), &repo).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A loopback server answering every request with `head` then `body`.
    async fn serve(head: &'static str, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let head = format!(
                    "{head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });
        format!("http://{addr}/a.tar.zst")
    }

    #[tokio::test]
    async fn downloads_a_2xx_body_and_refuses_other_answers() {
        let client = reqwest::Client::new();
        let url = serve("HTTP/1.1 200 OK", b"bundle".to_vec()).await;
        assert_eq!(download(&client, &url).await.expect("ok"), b"bundle");
        let url = serve("HTTP/1.1 404 Not Found", Vec::new()).await;
        let err = download(&client, &url).await.expect_err("404");
        assert!(err.to_string().contains("404"), "{err}");
    }
}
