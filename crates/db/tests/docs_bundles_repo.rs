//! `docs_bundles` / `docs_channels`: activation, rollback, frozen channels
//! and the channel version counter.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use vyasa_common::AppError;
use vyasa_db::repo::{Activation, ActivationGate, DocsBundlesRepo, NewDocsBundle};
use vyasa_testkit::TestDb;

fn id(n: u8) -> String {
    format!("{n:02x}").repeat(32)
}

async fn bundle(repo: &DocsBundlesRepo, n: u8, product: &str, state: &str) -> String {
    let bundle_id = id(n);
    repo.insert_bundle(&NewDocsBundle {
        bundle_id: &bundle_id,
        product,
        version: "0.3",
        source_commit: "abc",
        page_count: 10,
        bytes: 1000,
        state,
    })
    .await
    .expect("insert bundle");
    bundle_id
}

#[tokio::test]
async fn activation_keeps_last_good_and_rollback_swaps_back() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let a = bundle(&repo, 1, "engine", "checked").await;
    let b = bundle(&repo, 2, "engine", "checked").await;
    repo.upsert_channel("engine", "0-3", "0.3", 1, true)
        .await
        .unwrap();

    let v0 = repo.channels_version().await.unwrap();
    assert!(matches!(
        repo.activate("engine", "0-3", &a, ActivationGate::Checked)
            .await
            .unwrap(),
        Activation::Activated { .. }
    ));
    let v1 = repo.channels_version().await.unwrap();
    assert!(v1 > v0, "activation bumps the counter");
    assert_eq!(
        repo.activate("engine", "0-3", &a, ActivationGate::Checked)
            .await
            .unwrap(),
        Activation::Unchanged
    );
    assert_eq!(
        repo.channels_version().await.unwrap(),
        v1,
        "a no-op writes nothing"
    );

    repo.activate("engine", "0-3", &b, ActivationGate::Checked)
        .await
        .unwrap();
    let (_, rows) = repo.channels_at_version().await.unwrap();
    assert_eq!(rows[0].active_bundle.as_deref(), Some(b.as_str()));
    assert_eq!(rows[0].previous_bundle.as_deref(), Some(a.as_str()));
    assert_eq!(repo.bundle(&b).await.unwrap().unwrap().state, "active");

    assert!(
        matches!(
            repo.rollback_from("engine", "0-3", Some(&a), None).await,
            Err(AppError::Conflict { .. })
        ),
        "a rollback from a bundle the channel no longer serves changes nothing"
    );
    assert!(
        matches!(
            repo.rollback_from("engine", "0-3", None, Some(&b)).await,
            Err(AppError::Conflict { .. })
        ),
        "a rollback to a bundle that is no longer previous changes nothing"
    );
    let at = repo.channels_version().await.unwrap();
    // Two rollbacks that restore (b, a) still move the counter: a switch back at the old counter changes nothing.
    repo.rollback_from("engine", "0-3", Some(&b), Some(&a))
        .await
        .unwrap();
    repo.rollback_from("engine", "0-3", Some(&a), Some(&b))
        .await
        .unwrap();
    assert!(
        matches!(
            repo.rollback_at("engine", "0-3", Some(&b), Some(&a), at)
                .await,
            Err(AppError::Conflict { .. })
        ),
        "the counter moved since it was read"
    );
    let (_, rows) = repo.channels_at_version().await.unwrap();
    assert_eq!(rows[0].active_bundle.as_deref(), Some(b.as_str()));
    let at = repo.channels_version().await.unwrap();
    assert_eq!(
        repo.rollback_at("engine", "0-3", Some(&b), Some(&a), at)
            .await
            .unwrap(),
        Some((a.clone(), Some(b.clone())))
    );
    let (version, rows) = repo.channels_at_version().await.unwrap();
    assert_eq!(rows[0].active_bundle.as_deref(), Some(a.as_str()));
    assert_eq!(rows[0].previous_bundle.as_deref(), Some(b.as_str()));
    assert_eq!(version, repo.channels_version().await.unwrap());
    db.pool().close().await;
}

#[tokio::test]
async fn activation_refuses_frozen_foreign_and_failed_bundles() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let good = bundle(&repo, 1, "engine", "checked").await;
    let other = bundle(&repo, 2, "platform", "checked").await;
    let failed = bundle(&repo, 3, "engine", "failed").await;
    repo.upsert_channel("engine", "0-2", "0.2", 0, false)
        .await
        .unwrap();

    assert!(matches!(
        repo.activate("engine", "0-2", &other, ActivationGate::Checked)
            .await,
        Err(AppError::Validation { .. })
    ));
    assert!(matches!(
        repo.activate("engine", "0-2", &failed, ActivationGate::Checked)
            .await,
        Err(AppError::Validation { .. })
    ));
    assert!(matches!(
        repo.activate("engine", "nope", &good, ActivationGate::Checked)
            .await,
        Err(AppError::NotFound { .. })
    ));
    assert!(matches!(
        repo.activate("engine", "0-2", &id(9), ActivationGate::Checked)
            .await,
        Err(AppError::NotFound { .. })
    ));

    assert!(repo.set_frozen("engine", "0-2", true).await.unwrap());
    assert!(matches!(
        repo.activate("engine", "0-2", &good, ActivationGate::Checked)
            .await,
        Err(AppError::Conflict { .. })
    ));
    assert!(
        matches!(
            repo.rollback("engine", "0-2").await,
            Err(AppError::Conflict { .. })
        ),
        "a frozen channel is not rolled back"
    );
    assert!(repo.set_frozen("engine", "0-2", false).await.unwrap());
    assert_eq!(
        repo.rollback("engine", "0-2").await.unwrap(),
        None,
        "no previous bundle"
    );
    assert!(matches!(
        repo.rollback("engine", "nope").await,
        Err(AppError::NotFound { .. })
    ));
    assert!(!repo.set_frozen("engine", "nope", true).await.unwrap());
    db.pool().close().await;
}

#[tokio::test]
async fn one_latest_channel_per_product_and_reserved_slugs_refused() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    repo.upsert_channel("engine", "0-2", "0.2", 0, true)
        .await
        .unwrap();
    repo.upsert_channel("engine", "0-3", "0.3", 1, true)
        .await
        .unwrap();
    repo.upsert_channel("platform", "0-1", "0.1", 0, true)
        .await
        .unwrap();
    let (_, rows) = repo.channels_at_version().await.unwrap();
    let latest: Vec<_> = rows
        .iter()
        .filter(|r| r.latest)
        .map(|r| format!("{}/{}", r.product, r.slug))
        .collect();
    assert_eq!(latest, ["engine/0-3", "platform/0-1"]);

    for bad in ["_search", "_preview", "", "A", "a/b", "../x"] {
        assert!(
            repo.upsert_channel("engine", bad, "x", 0, false)
                .await
                .is_err(),
            "slug {bad:?} must be refused"
        );
    }
    db.pool().close().await;
}

#[tokio::test]
async fn set_state_moves_only_from_the_expected_state() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let b = bundle(&repo, 7, "engine", "uploaded").await;
    assert!(!repo
        .set_state(&b, "verified", "checked")
        .await
        .expect("cas"));
    assert!(repo
        .set_state(&b, "uploaded", "verified")
        .await
        .expect("cas"));
    assert!(
        !repo
            .set_state(&b, "uploaded", "refused")
            .await
            .expect("cas"),
        "a second job loses"
    );
    assert_eq!(
        repo.bundle(&b).await.expect("db").expect("row").state,
        "verified"
    );
    assert!(!repo
        .set_state(&id(99), "uploaded", "verified")
        .await
        .expect("cas"));
    assert!(
        repo.set_state(&b, "verified", "nonsense").await.is_err(),
        "the table's check refuses unknown states"
    );
    db.pool().close().await;
}

#[tokio::test]
async fn the_checked_gate_serves_only_checked_or_once_active_bundles() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let uploaded = bundle(&repo, 1, "engine", "uploaded").await;
    let verified = bundle(&repo, 2, "engine", "verified").await;
    let checked = bundle(&repo, 3, "engine", "checked").await;
    let refused = bundle(&repo, 4, "engine", "refused").await;
    repo.upsert_channel("engine", "0-3", "0.3", 0, false)
        .await
        .unwrap();

    for not_checked in [&uploaded, &verified, &refused] {
        assert!(
            matches!(
                repo.activate("engine", "0-3", not_checked, ActivationGate::Checked)
                    .await,
                Err(AppError::Validation { .. })
            ),
            "{not_checked} must not be served unchecked"
        );
    }
    assert!(matches!(
        repo.activate("engine", "0-3", &checked, ActivationGate::Checked)
            .await
            .unwrap(),
        Activation::Activated { .. }
    ));
    // The force path serves a verified bundle, never a refused one.
    assert!(matches!(
        repo.activate("engine", "0-3", &verified, ActivationGate::Force)
            .await
            .unwrap(),
        Activation::Activated { .. }
    ));
    assert!(matches!(
        repo.activate("engine", "0-3", &refused, ActivationGate::Force)
            .await,
        Err(AppError::Validation { .. })
    ));
    // After a rollback the once-active bundle may be served again.
    assert!(repo.rollback("engine", "0-3").await.unwrap().is_some());
    assert!(matches!(
        repo.activate("engine", "0-3", &verified, ActivationGate::Checked)
            .await
            .unwrap(),
        Activation::Activated { .. }
    ));
    db.pool().close().await;
}
