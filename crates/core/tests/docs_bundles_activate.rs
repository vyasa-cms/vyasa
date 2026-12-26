//! `vyasa docs activate` against a database: a bundle is recorded, its channel created on first use, a second
//! bundle keeps the first as last-good, a frozen channel refuses before it changes, a failed activation writes
//! nothing, and an archive is unpacked and stored where the other nodes fetch it; the CLI's gate checks the HTML
//! against the sanitizer first, and under the API's gate only a recorded bundle that passed the check is served,
//! with nothing created for one that did not.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use vyasa_common::AppError;
use vyasa_core::docs_bundles::test_bundle::bundle;
use vyasa_core::docs_bundles::unpack::unpack;
use vyasa_core::docs_bundles::warm::storage_path;
use vyasa_core::docs_bundles::{activate_archive, activate_unpacked, ActivateRequest, Cache};
use vyasa_core::media::{LocalFsBackend, StorageBackend};
use vyasa_db::repo::ActivationGate::{Checked, Force};
use vyasa_db::repo::{Activation, DocsBundlesRepo, NewDocsBundle};
use vyasa_testkit::TestDb;

struct Site {
    dirs: (tempfile::TempDir, tempfile::TempDir),
    cache: Arc<Cache>,
    storage: LocalFsBackend,
}

fn site() -> Site {
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let store_dir = tempfile::tempdir().expect("tempdir");
    Site {
        cache: Arc::new(Cache::new(cache_dir.path())),
        storage: LocalFsBackend::new(store_dir.path()),
        dirs: (cache_dir, store_dir),
    }
}

/// An `engine/0-3` bundle (one root page, its text `body`): its id and archive.
fn archive(body: &str) -> (String, Vec<u8>) {
    let html = format!("<p>{body}</p>");
    bundle(
        "0-3",
        &[
            ("pages/_root.html", html.as_str()),
            ("pages/_root.json", r#"{"title":"Root"}"#),
        ],
    )
}

/// An `engine/0-3` bundle unpacked in the site's cache with its archive in storage; returns its id.
async fn unpacked(site: &Site, body: &str) -> String {
    let (id, bytes) = archive(body);
    unpack(bytes.as_slice(), site.cache.dir(), Some(&id)).expect("unpacks");
    site.storage
        .put(&storage_path(&id), &bytes)
        .await
        .expect("put");
    id
}

/// A sanitizer every test page passes.
fn same(html: &str) -> String {
    html.to_owned()
}

/// A sanitizer the test page `<p>…</p>` does not pass.
fn strict(html: &str) -> String {
    html.replace("<p>", "")
}

fn req(id: &str, latest: bool) -> ActivateRequest<'_> {
    ActivateRequest {
        product: "engine",
        slug: "0-3",
        bundle_id: id,
        label: None,
        position: None,
        latest,
    }
}

#[tokio::test]
async fn activate_records_creates_and_keeps_last_good() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let a = unpacked(&site, "a").await;
    let b = unpacked(&site, "b").await;
    let activate = |id: &str, latest: bool| {
        let id = id.to_owned();
        let (repo, site) = (&repo, &site);
        async move {
            activate_unpacked(
                repo,
                &site.cache,
                &site.storage,
                &req(&id, latest),
                Force,
                &same,
            )
            .await
        }
    };

    assert!(matches!(
        activate(&a, true).await.unwrap(),
        Activation::Activated { .. }
    ));
    let row = repo.bundle(&a).await.unwrap().expect("recorded");
    assert_eq!((row.state.as_str(), row.page_count), ("active", 1));
    let (_, channels) = repo.channels_at_version().await.unwrap();
    assert_eq!(channels.len(), 1);
    let c = &channels[0];
    assert_eq!((c.label.as_str(), c.position, c.latest), ("0-3", 0, true));
    assert_eq!(c.active_bundle.as_deref(), Some(a.as_str()));

    assert_eq!(activate(&a, false).await.unwrap(), Activation::Unchanged);
    // A new label for the bundle it already serves: done, and said.
    let mut renamed = req(&a, false);
    renamed.label = Some("zero three");
    assert_eq!(
        activate_unpacked(&repo, &site.cache, &site.storage, &renamed, Force, &same)
            .await
            .unwrap(),
        Activation::Updated {
            label: true,
            position: false,
            latest: false
        }
    );
    // An existing channel keeps its latest mark when the flag is not given.
    activate(&b, false).await.unwrap();
    let (_, channels) = repo.channels_at_version().await.unwrap();
    assert!(channels[0].latest);
    assert_eq!(channels[0].active_bundle.as_deref(), Some(b.as_str()));
    assert_eq!(channels[0].previous_bundle.as_deref(), Some(a.as_str()));
}

#[tokio::test]
async fn a_frozen_channel_refuses_without_changing() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let a = unpacked(&site, "a").await;
    let b = unpacked(&site, "b").await;
    activate_unpacked(
        &repo,
        &site.cache,
        &site.storage,
        &req(&a, false),
        Force,
        &same,
    )
    .await
    .unwrap();
    assert!(repo.set_frozen("engine", "0-3", true).await.unwrap());

    let mut relabel = req(&b, true);
    relabel.label = Some("new");
    let err = activate_unpacked(&repo, &site.cache, &site.storage, &relabel, Force, &same)
        .await
        .expect_err("frozen");
    assert!(matches!(err, AppError::Conflict { .. }), "{err}");
    let (_, channels) = repo.channels_at_version().await.unwrap();
    let c = &channels[0];
    assert_eq!((c.label.as_str(), c.latest), ("0-3", false));
    assert_eq!(c.active_bundle.as_deref(), Some(a.as_str()));
    // Re-activating what it already serves is not a change.
    assert_eq!(
        activate_unpacked(
            &repo,
            &site.cache,
            &site.storage,
            &req(&a, false),
            Force,
            &same
        )
        .await
        .unwrap(),
        Activation::Unchanged
    );
}

#[tokio::test]
async fn an_activation_that_fails_at_the_last_step_writes_nothing() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let a = unpacked(&site, "a").await;
    // The site refused this bundle before: the activation itself fails, after the channel step.
    repo.insert_bundle(&NewDocsBundle {
        bundle_id: &a,
        product: "engine",
        version: "0.3",
        source_commit: "c",
        page_count: 1,
        bytes: 1,
        state: "refused",
    })
    .await
    .unwrap();
    let before = repo.channels_version().await.unwrap();
    let err = activate_unpacked(
        &repo,
        &site.cache,
        &site.storage,
        &req(&a, true),
        Force,
        &same,
    )
    .await
    .expect_err("refused");
    assert!(err.to_string().contains("cannot be served"), "{err}");
    let (after, channels) = repo.channels_at_version().await.unwrap();
    assert!(channels.is_empty(), "{channels:?}");
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_bundle_whose_archive_is_not_in_storage_is_refused() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let (id, bytes) = archive("a");
    unpack(bytes.as_slice(), site.cache.dir(), Some(&id)).expect("unpacks");
    let err = activate_unpacked(
        &repo,
        &site.cache,
        &site.storage,
        &req(&id, true),
        Force,
        &same,
    )
    .await
    .expect_err("not stored");
    assert!(err.to_string().contains("--archive"), "{err}");
    assert!(repo.channels_at_version().await.unwrap().1.is_empty());
    assert!(repo.bundle(&id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_stored_archive_that_is_not_this_bundle_is_refused() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let (id, bytes) = archive("a");
    unpack(bytes.as_slice(), site.cache.dir(), Some(&id)).expect("unpacks");
    let (_, other_bytes) = archive("b");
    // Another bundle's archive under this id, then a truncated copy of its own.
    for stored in [other_bytes.as_slice(), &bytes[..bytes.len() / 2]] {
        site.storage
            .put(&storage_path(&id), stored)
            .await
            .expect("put");
        let err = activate_unpacked(
            &repo,
            &site.cache,
            &site.storage,
            &req(&id, true),
            Force,
            &same,
        )
        .await
        .expect_err("not this bundle");
        assert!(matches!(err, AppError::Validation { .. }), "{err}");
        assert!(err.to_string().contains("not this bundle's"), "{err}");
        assert!(repo.channels_at_version().await.unwrap().1.is_empty());
        assert!(repo.bundle(&id).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn an_archive_is_unpacked_stored_and_activated() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let (id, bytes) = archive("a");
    let file = tempfile::NamedTempFile::new().expect("file");
    std::fs::write(file.path(), &bytes).expect("write");

    let done = activate_archive(
        &repo,
        &site.cache,
        &site.storage,
        file.path(),
        &req(&id, true),
        &same,
    )
    .await
    .unwrap();
    assert!(matches!(done, Activation::Activated { .. }));
    assert!(site.cache.is_unpacked(&id));
    // The command exits once the activation is recorded: the folder is on disk and marked before it returns.
    let cache_dir = site.cache.dir();
    assert!(cache_dir.join(format!("{id}.unpacked")).is_file());
    assert!(!cache_dir.join(format!("{id}.boot")).exists());
    assert_eq!(site.storage.get(&storage_path(&id)).await.unwrap(), bytes);

    // Again with the same archive: the object already holds these bytes and is not rewritten (a rewrite truncates
    // it first, and a node fetching meanwhile would read a short archive).
    let object = site.dirs.1.path().join(storage_path(&id));
    let written = std::fs::metadata(&object).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let again = activate_archive(
        &repo,
        &site.cache,
        &site.storage,
        file.path(),
        &req(&id, true),
        &same,
    )
    .await
    .unwrap();
    assert_eq!(again, Activation::Unchanged);
    assert_eq!(
        std::fs::metadata(&object).unwrap().modified().unwrap(),
        written
    );

    // An archive that is not the named bundle is refused before anything is stored.
    let (other, other_bytes) = archive("b");
    std::fs::write(file.path(), &other_bytes).expect("write");
    let err = activate_archive(
        &repo,
        &site.cache,
        &site.storage,
        file.path(),
        &req(&id, true),
        &same,
    )
    .await
    .expect_err("wrong id");
    assert!(err.to_string().contains("was expected"), "{err}");
    assert!(site.storage.get(&storage_path(&other)).await.is_err());
}

#[tokio::test]
async fn the_checked_gate_serves_only_a_checked_bundle_and_creates_nothing_before() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let a = unpacked(&site, "aaa").await;

    let err = activate_unpacked(
        &repo,
        &site.cache,
        &site.storage,
        &req(&a, true),
        Checked,
        &same,
    )
    .await
    .expect_err("not recorded");
    assert!(err.to_string().contains("not recorded"), "{err}");
    assert!(repo.bundle(&a).await.unwrap().is_none(), "nothing recorded");
    for state in ["uploaded", "verified"] {
        sqlx::query("DELETE FROM docs_bundles")
            .execute(db.pool())
            .await
            .unwrap();
        repo.insert_bundle(&NewDocsBundle {
            bundle_id: &a,
            product: "engine",
            version: "0.3",
            source_commit: "aaa",
            page_count: 1,
            bytes: 11,
            state,
        })
        .await
        .unwrap();
        let err = activate_unpacked(
            &repo,
            &site.cache,
            &site.storage,
            &req(&a, true),
            Checked,
            &same,
        )
        .await
        .expect_err("not checked");
        assert!(err.to_string().contains("must pass the check"), "{err}");
    }
    let (_, channels) = repo.channels_at_version().await.unwrap();
    assert!(
        channels.is_empty(),
        "no channel created for a refused bundle"
    );

    sqlx::query("UPDATE docs_bundles SET state = 'checked'")
        .execute(db.pool())
        .await
        .unwrap();
    assert!(matches!(
        activate_unpacked(
            &repo,
            &site.cache,
            &site.storage,
            &req(&a, true),
            Checked,
            &same
        )
        .await
        .unwrap(),
        Activation::Activated { .. }
    ));
    assert_eq!(repo.bundle(&a).await.unwrap().unwrap().state, "active");
}

#[tokio::test]
async fn a_forced_activation_checks_the_html_first_and_promotes_an_uploaded_bundle() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let a = unpacked(&site, "aaa").await;

    let err = activate_unpacked(
        &repo,
        &site.cache,
        &site.storage,
        &req(&a, true),
        Force,
        &strict,
    )
    .await
    .expect_err("not a fixed point");
    assert!(matches!(err, AppError::Validation { .. }), "{err}");
    assert!(err.to_string().contains("pages/_root.html"), "{err}");
    assert!(repo.bundle(&a).await.unwrap().is_none(), "nothing recorded");
    let (_, channels) = repo.channels_at_version().await.unwrap();
    assert!(channels.is_empty(), "no channel created");

    // Left `uploaded` by an import whose verify stopped: refused while the HTML fails, served once it passes.
    repo.insert_bundle(&NewDocsBundle {
        bundle_id: &a,
        product: "engine",
        version: "0.3",
        source_commit: "aaa",
        page_count: 1,
        bytes: 11,
        state: "uploaded",
    })
    .await
    .unwrap();
    activate_unpacked(
        &repo,
        &site.cache,
        &site.storage,
        &req(&a, true),
        Force,
        &strict,
    )
    .await
    .expect_err("still not a fixed point");
    assert_eq!(repo.bundle(&a).await.unwrap().unwrap().state, "uploaded");
    assert!(matches!(
        activate_unpacked(
            &repo,
            &site.cache,
            &site.storage,
            &req(&a, true),
            Force,
            &same
        )
        .await
        .unwrap(),
        Activation::Activated { .. }
    ));
    assert_eq!(repo.bundle(&a).await.unwrap().unwrap().state, "active");
}

#[tokio::test]
async fn the_repo_refuses_an_uploaded_bundle_even_when_forced() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let site = site();
    let a = unpacked(&site, "aaa").await;
    repo.insert_bundle(&NewDocsBundle {
        bundle_id: &a,
        product: "engine",
        version: "0.3",
        source_commit: "aaa",
        page_count: 1,
        bytes: 11,
        state: "uploaded",
    })
    .await
    .unwrap();
    repo.upsert_channel("engine", "0-3", "0.3", 0, false)
        .await
        .unwrap();
    let err = repo
        .activate("engine", "0-3", &a, Force)
        .await
        .expect_err("uploaded");
    assert!(err.to_string().contains("sanitizer"), "{err}");
}
