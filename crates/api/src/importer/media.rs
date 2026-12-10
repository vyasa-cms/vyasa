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

async fn fetch(url: &str) -> Result<Vec<u8>, AppError> {
    check_media_url(url)?;
    // Blocking IO inside spawn_blocking keeps the async surface honest.
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || {
        match ureq::get(&url)
            .timeout(std::time::Duration::from_secs(60))
            .call()
        {
            Ok(r) => read_capped(r.into_reader(), &url),
            Err(e) => Err(AppError::internal_msg(format!("media fetch {url}: {e}"))),
        }
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("media task: {e}")))?
}

/// Fetches many urls with bounded concurrency (fetches run in parallel;
/// stores serialize through the service).
pub async fn download_many(
    service: &vyasa_core::media::MediaService,
    owner_id: i64,
    items: Vec<(String, String)>,
    concurrency: usize,
) -> Vec<(String, Result<i64, String>)> {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    let mut fetched = Vec::with_capacity(items.len());
    for (name, url) in &items {
        let permit = std::sync::Arc::clone(&sem);
        let url = url.clone();
        let name = name.clone();
        fetched.push(tokio::spawn(async move {
            let _permit = permit.acquire_owned().await;
            let bytes = fetch(&url).await;
            (name, url, bytes)
        }));
    }
    let mut out = Vec::with_capacity(fetched.len());
    for f in fetched {
        match f.await {
            Ok((name, _url, Ok(bytes))) => {
                match service.upload(owner_id, &name, bytes, None, None).await {
                    Ok(row) => out.push((name, Ok(row.id))),
                    Err(e) => out.push((name, Err(e.to_string()))),
                }
            }
            Ok((name, _url, Err(e))) => out.push((name, Err(e.to_string()))),
            Err(e) => out.push((String::new(), Err(format!("join: {e}")))),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{check_media_url, read_capped, MAX_BYTES};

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
