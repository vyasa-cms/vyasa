//! Media fetching for the importer: bounded-concurrency downloads from
//! the source uploads URL, stored through [`MediaService`].
//!
//! The jobs queue (phase 16) remains the runtime path for user-triggered
//! fetches; the CLI runs these inline so an import is self-contained
//! without a running server worker pool (deviation recorded in
//! PHASE-29.md).

use vyasa_common::AppError;
use vyasa_core::media::MAX_BYTES;

/// Refuses a media base URL that is not https: attachments are fetched
/// from it and stored as this site's media.
///
/// # Errors
/// Returns [`AppError::Validation`] for any other scheme.
pub fn check_media_url(url: &str) -> Result<(), AppError> {
    if url.starts_with("https://") {
        Ok(())
    } else {
        Err(AppError::validation(format!(
            "--media-url must start with https://: {url}"
        )))
    }
}

/// Reads at most [`MAX_BYTES`] from `reader`; a longer body is refused
/// without being held in memory.
fn read_capped(reader: impl std::io::Read, url: &str) -> Result<Vec<u8>, AppError> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    let limit = u64::try_from(MAX_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    if reader.take(limit).read_to_end(&mut buf).is_err() {
        return Err(AppError::internal_msg(format!("media read {url}")));
    }
    if buf.len() > MAX_BYTES {
        return Err(AppError::validation(format!(
            "media {url} is larger than the {} MB upload limit",
            MAX_BYTES / (1024 * 1024)
        )));
    }
    Ok(buf)
}

/// The agent every media fetch uses: https only, for the first request
/// and for every redirect (an `https://` to `http://` redirect is refused),
/// with a 60 s timeout.
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .https_only(true)
        .timeout(std::time::Duration::from_secs(60))
        .build()
}

async fn fetch(agent: ureq::Agent, url: String) -> Result<Vec<u8>, AppError> {
    check_media_url(&url)?;
    // Blocking IO inside spawn_blocking keeps the async surface honest.
    tokio::task::spawn_blocking(move || match agent.get(&url).call() {
        Ok(r) => read_capped(r.into_reader(), &url),
        Err(e) => Err(AppError::internal_msg(format!("media fetch {url}: {e}"))),
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("media task: {e}")))?
}

/// What happened to one attachment.
#[derive(Debug, PartialEq, Eq)]
pub enum MediaOutcome {
    /// Stored as a new media row.
    Stored(i64),
    /// The same bytes are already stored (an earlier run of the import);
    /// nothing was written.
    AlreadyThere(i64),
    /// Fetching or storing failed.
    Failed(String),
}

/// Stores fetched bytes unless a media row already holds what they would
/// be stored as (an SVG is compared in its sanitised form), so running the
/// import again does not store every file twice.
pub(crate) async fn store(
    service: &vyasa_core::media::MediaService,
    owner_id: i64,
    name: &str,
    bytes: Vec<u8>,
) -> MediaOutcome {
    match service.duplicate_of_upload(name, &bytes).await {
        Ok(Some(row)) => return MediaOutcome::AlreadyThere(row.id),
        Ok(None) => {}
        Err(e) => return MediaOutcome::Failed(e.to_string()),
    }
    match service.upload(owner_id, name, bytes, None, None).await {
        Ok(row) => MediaOutcome::Stored(row.id),
        Err(e) => MediaOutcome::Failed(e.to_string()),
    }
}

/// Fetches `(name, url)` items, at most `concurrency` at a time, and
/// stores each in order. At most `concurrency` fetched bodies exist at
/// once: a finished fetch waits for its turn to be stored, and no new
/// fetch starts until a stored item frees its slot.
pub async fn download_many(
    service: &vyasa_core::media::MediaService,
    owner_id: i64,
    items: Vec<(String, String)>,
    concurrency: usize,
) -> Vec<(String, MediaOutcome)> {
    use futures_util::StreamExt as _;
    let agent = agent();
    let mut fetched = futures_util::stream::iter(items)
        .map(|(name, url)| {
            let agent = agent.clone();
            async move { (name, fetch(agent, url).await) }
        })
        .buffered(concurrency.max(1));
    let mut out = Vec::new();
    while let Some((name, bytes)) = fetched.next().await {
        let outcome = match bytes {
            Ok(bytes) => store(service, owner_id, &name, bytes).await,
            Err(e) => MediaOutcome::Failed(e.to_string()),
        };
        out.push((name, outcome));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{agent, check_media_url, read_capped, MAX_BYTES};

    #[test]
    fn the_fetch_agent_refuses_plain_http() {
        // The same check runs on every redirect hop, so an https URL that
        // redirects to http is refused too (ureq `https_only`).
        let err = agent()
            .get("http://127.0.0.1:9/never-contacted")
            .call()
            .expect_err("plain http refused");
        assert!(
            err.to_string().contains("https_only"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn only_https_media_urls_are_accepted() {
        assert!(check_media_url("https://old.example.com/wp-content/uploads").is_ok());
        assert!(check_media_url("http://old.example.com/wp-content/uploads").is_err());
        assert!(check_media_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn a_body_over_the_upload_limit_is_refused() {
        let at_limit = vec![0u8; MAX_BYTES];
        assert_eq!(
            read_capped(at_limit.as_slice(), "u")
                .expect("at limit")
                .len(),
            MAX_BYTES
        );
        let over = vec![0u8; MAX_BYTES + 1];
        assert!(read_capped(over.as_slice(), "u").is_err());
    }
}
