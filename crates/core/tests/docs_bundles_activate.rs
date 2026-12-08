//! `vyasa docs activate` against a database: an unpacked bundle is recorded, its channel created on first use,
//! a second bundle keeps the first as last-good, and a frozen channel refuses before it changes; under the API's
//! gate only a recorded bundle that passed the check is served, and nothing is created for one that did not.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;

use serde_json::json;
use vyasa_common::AppError;
use vyasa_core::docs_bundles::manifest::{bundle_id_of, FORMAT};
use vyasa_core::docs_bundles::{activate_unpacked, ActivateRequest, Cache};
use vyasa_db::repo::ActivationGate::{Checked, Force};
use vyasa_db::repo::{Activation, DocsBundlesRepo, NewDocsBundle};
use vyasa_testkit::TestDb;

/// Writes an unpacked `engine/0-3` bundle (one root page) into `dir` and returns its id.
fn unpacked(dir: &Path, commit: &str) -> String {
    let html = "<p>root</p>";
    let mut m = json!({
        "format": FORMAT, "bundle_id": "", "product": "engine", "version": "0.3", "version_slug": "0-3",
        "label": "0.3", "source": {"repo": "r", "ref": "v", "commit": commit},
        "page_count": 1, "total_bytes": html.len(), "pages": [{"path": "", "title": "Root"}],
        "files": [{"path": "pages/_root.html", "size": html.len(), "sha256": "00"}],
    });
    let id = bundle_id_of(&m).expect("id");
    m["bundle_id"] = json!(id);
    let root = dir.join(&id);
    std::fs::create_dir_all(root.join("pages")).expect("mkdir");
    std::fs::write(root.join("pages/_root.html"), html).expect("page");
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_vec_pretty(&m).expect("json"),
    )
    .expect("manifest");
    id
}

/// A sanitizer every test page passes.
fn same(html: &str) -> String {
    html.to_owned()
}

/// A sanitizer the test page `<p>root</p>` does not pass.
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
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path());
    let a = unpacked(dir.path(), "aaa");
    let b = unpacked(dir.path(), "bbb");

    assert_eq!(
        activate_unpacked(&repo, &cache, &req(&a, true), Force, &same)
            .await
            .unwrap(),
        Activation::Activated
    );
    let row = repo.bundle(&a).await.unwrap().expect("recorded");
    assert_eq!((row.state.as_str(), row.page_count), ("active", 1));
    let (_, channels) = repo.channels_at_version().await.unwrap();
    assert_eq!(channels.len(), 1);
    let c = &channels[0];
    assert_eq!((c.label.as_str(), c.position, c.latest), ("0.3", 0, true));
    assert_eq!(c.active_bundle.as_deref(), Some(a.as_str()));

    assert_eq!(
        activate_unpacked(&repo, &cache, &req(&a, false), Force, &same)
            .await
            .unwrap(),
        Activation::Unchanged
    );
    // An existing channel keeps its latest mark when the flag is not given.
    activate_unpacked(&repo, &cache, &req(&b, false), Force, &same)
        .await
        .unwrap();
    let (_, channels) = repo.channels_at_version().await.unwrap();
    assert!(channels[0].latest);
    assert_eq!(channels[0].active_bundle.as_deref(), Some(b.as_str()));
    assert_eq!(channels[0].previous_bundle.as_deref(), Some(a.as_str()));
}

#[tokio::test]
async fn a_frozen_channel_refuses_without_changing() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path());
    let a = unpacked(dir.path(), "aaa");
    let b = unpacked(dir.path(), "bbb");
    activate_unpacked(&repo, &cache, &req(&a, false), Force, &same)
        .await
        .unwrap();
    assert!(repo.set_frozen("engine", "0-3", true).await.unwrap());

    let mut relabel = req(&b, true);
    relabel.label = Some("new");
    let err = activate_unpacked(&repo, &cache, &relabel, Force, &same)
        .await
        .expect_err("frozen");
    assert!(matches!(err, AppError::Conflict { .. }), "{err}");
    let (_, channels) = repo.channels_at_version().await.unwrap();
    let c = &channels[0];
    assert_eq!((c.label.as_str(), c.latest), ("0.3", false));
    assert_eq!(c.active_bundle.as_deref(), Some(a.as_str()));
    // Re-activating what it already serves is not a change.
    assert_eq!(
        activate_unpacked(&repo, &cache, &req(&a, false), Force, &same)
            .await
            .unwrap(),
        Activation::Unchanged
    );
}

#[tokio::test]
async fn the_checked_gate_serves_only_a_checked_bundle_and_creates_nothing_before() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path());
    let a = unpacked(dir.path(), "aaa");

    let err = activate_unpacked(&repo, &cache, &req(&a, true), Checked, &same)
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
        let err = activate_unpacked(&repo, &cache, &req(&a, true), Checked, &same)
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
    assert_eq!(
        activate_unpacked(&repo, &cache, &req(&a, true), Checked, &same)
            .await
            .unwrap(),
        Activation::Activated
    );
    assert_eq!(repo.bundle(&a).await.unwrap().unwrap().state, "active");
}

#[tokio::test]
async fn a_forced_activation_checks_the_html_first_and_promotes_an_uploaded_bundle() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path());
    let a = unpacked(dir.path(), "aaa");

    let err = activate_unpacked(&repo, &cache, &req(&a, true), Force, &strict)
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
    activate_unpacked(&repo, &cache, &req(&a, true), Force, &strict)
        .await
        .expect_err("still not a fixed point");
    assert_eq!(repo.bundle(&a).await.unwrap().unwrap().state, "uploaded");
    assert_eq!(
        activate_unpacked(&repo, &cache, &req(&a, true), Force, &same)
            .await
            .unwrap(),
        Activation::Activated
    );
    assert_eq!(repo.bundle(&a).await.unwrap().unwrap().state, "active");
}

#[tokio::test]
async fn the_repo_refuses_an_uploaded_bundle_even_when_forced() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let dir = tempfile::tempdir().expect("tempdir");
    let a = unpacked(dir.path(), "aaa");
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
