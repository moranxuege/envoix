use std::fs;
use std::path::Path;

use super::*;
use crate::job::{CompressionPolicyV2, EntryContentDigestV2};

async fn prepared(paths: &[&Path]) -> CanonicalTransferJob {
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    for path in paths {
        job.add_local_path(path.canonicalize().unwrap())
            .await
            .unwrap();
    }
    job.prepare_all().await.unwrap();
    job
}

#[tokio::test]
async fn concurrent_admission_preserves_whole_tasks_and_caps_payload() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("jobs");
    let store = TransferJobStore::new(&root);
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::write(&a, b"abc").unwrap();
    fs::write(&b, b"def").unwrap();
    let first = prepared(&[&a, &b]).await;
    let second = prepared(&[&a, &b]).await;
    let (one, two) = tokio::join!(
        store.seal_with_budget(first, 9),
        store.seal_with_budget(second, 9)
    );
    let one = one.unwrap();
    let two = two.unwrap();
    assert_ne!(one.1, two.1);
    assert!(fits_budget(&root, 6).unwrap());
    assert!(!fits_budget(&root, 5).unwrap());
    fs::remove_file(a).unwrap();
    fs::remove_file(b).unwrap();
    for (job, cached) in [one, two] {
        let restored = store.load(job.job_id()).await.unwrap().unwrap();
        assert_eq!(restored.sealed_offer_bytes(), job.sealed_offer_bytes());
        assert_eq!(
            store
                .job_path(job.job_id())
                .with_extension("cache")
                .exists(),
            cached
        );
        let manifest = restored.sendable_manifest().unwrap();
        assert!(
            manifest.entries.iter().all(|entry| matches!(
                entry.content_digest,
                EntryContentDigestV2::Known(_)
            ) == cached)
        );
        for id in 0..2 {
            assert_eq!(
                restored
                    .source_for_sealed_entry(id)
                    .unwrap()
                    .open()
                    .await
                    .is_ok(),
                cached
            );
        }
    }
}

#[tokio::test]
async fn over_threshold_uses_references_even_when_each_file_fits() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::File::create(&a)
        .unwrap()
        .set_len(MAX_TASK_BYTES)
        .unwrap();
    fs::write(&b, b"x").unwrap();
    let job = prepared(&[&a, &b]).await;
    assert_eq!(
        job.inventory_summary().total_plaintext_bytes,
        MAX_TASK_BYTES + 1
    );
    let store = TransferJobStore::new(dir.path());
    let (mut sealed, cached) = store.seal_for_outbox(job).await.unwrap();
    assert!(!cached);
    assert!(
        !store
            .job_path(sealed.job_id())
            .with_extension("cache")
            .exists()
    );
    store.cancel_saved_job(&mut sealed).await.unwrap();
    assert_eq!(fs::metadata(a).unwrap().len(), MAX_TASK_BYTES);
    assert_eq!(fs::read(b).unwrap(), b"x");
}

#[tokio::test]
async fn source_change_rolls_back_partial_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::write(&a, b"a").unwrap();
    fs::write(&b, b"b").unwrap();
    let job = prepared(&[&a, &b]).await;
    let store = TransferJobStore::new(dir.path());
    fs::write(&b, b"changed").unwrap();
    let (job, cached) = store.seal_for_outbox(job).await.unwrap();
    assert!(!cached);
    assert!(
        !store
            .job_path(job.job_id())
            .with_extension("cache")
            .exists()
    );
    assert!(
        job.sendable_manifest()
            .unwrap()
            .entries
            .iter()
            .all(|entry| entry.content_digest == EntryContentDigestV2::Deferred)
    );
    job.source_for_sealed_entry(0)
        .unwrap()
        .open()
        .await
        .unwrap();
    assert!(
        job.source_for_sealed_entry(1)
            .unwrap()
            .open()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn exact_budget_preserves_nested_files_and_retries_without_originals() {
    let dir = tempfile::tempdir().unwrap();
    let store = TransferJobStore::new(dir.path().join("jobs"));
    let folder = dir.path().join("folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("first"), b"data").unwrap();
    fs::write(folder.join("second"), b"").unwrap();
    let job = prepared(&[&folder]).await;
    let stale = job.clone();
    let path = store.job_path(job.job_id()).with_extension("cache");
    let (sealed, cached) = store.seal_with_budget(job, 4).await.unwrap();
    assert!(cached);
    assert!(store.cancel_saved_job(&mut stale.clone()).await.is_err());
    fs::remove_dir_all(&folder).unwrap();
    assert!(store.seal_for_outbox(stale.clone()).await.is_err());
    let mut retry = store.load(sealed.job_id()).await.unwrap().unwrap();
    assert!(store.seal_saved_for_outbox(&mut retry).await.unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        for file in fs::read_dir(&path).unwrap() {
            assert_eq!(
                file.unwrap().metadata().unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }
    assert_eq!(retry.sealed_offer_bytes(), sealed.sealed_offer_bytes());
    assert_eq!(retry.selection_revision(), sealed.selection_revision());
    for id in 1..=2 {
        let source = retry.source_for_sealed_entry(id).unwrap();
        source.hash().await.unwrap();
    }
    let blocked = store.temporary_job_path(retry.job_id());
    fs::create_dir(&blocked).unwrap();
    assert!(store.cancel_saved_job(&mut retry).await.is_err());
    assert_eq!(retry.lifecycle(), JobLifecycle::Sealed);
    assert!(path.exists());
    fs::remove_dir(blocked).unwrap();
    store.cancel_saved_job(&mut retry).await.unwrap();
    store.cancel_saved_job(&mut retry).await.unwrap();
    assert!(!path.exists());
    assert!(store.seal_for_outbox(stale).await.is_err());
    assert!(store.seal_for_outbox(sealed).await.is_err());
}

#[tokio::test]
async fn failed_publication_releases_only_the_new_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let store = TransferJobStore::new(dir.path());
    let original = dir.path().join("a");
    fs::write(&original, b"keep").unwrap();
    let mut job = prepared(&[&original]).await;
    store.save(&job).await.unwrap();
    let id = job.job_id();
    let blocked = store.temporary_job_path(id);
    fs::create_dir(&blocked).unwrap();
    assert!(store.seal_saved_for_outbox(&mut job).await.is_err());
    assert_eq!(job.lifecycle(), JobLifecycle::ReadyToSend);
    assert!(!store.job_path(id).with_extension("cache").exists());
    let restored = store.load(id).await.unwrap().unwrap();
    assert_eq!(restored.lifecycle(), JobLifecycle::ReadyToSend);
    assert_eq!(fs::read(&original).unwrap(), b"keep");
    fs::remove_dir(blocked).unwrap();
    assert!(store.seal_saved_for_outbox(&mut job).await.unwrap());
}

#[tokio::test]
async fn removed_draft_cannot_be_recreated_by_a_stale_handle() {
    let dir = tempfile::tempdir().unwrap();
    let store = TransferJobStore::new(dir.path());
    let original = dir.path().join("original");
    fs::write(&original, b"keep").unwrap();
    let mut opened = prepared(&[&original]).await;
    let path = store.job_path(opened.job_id());
    store.save(&opened).await.unwrap();
    assert!(store.seal_for_outbox(opened.clone()).await.is_err());
    fs::remove_file(&path).unwrap();
    assert!(store.seal_saved_for_outbox(&mut opened).await.is_err());
    assert!(store.cancel_saved_job(&mut opened).await.is_err());
    assert_eq!(opened.lifecycle(), JobLifecycle::ReadyToSend);
    assert!(!path.exists());
    assert!(!path.with_extension("cache").exists());
    assert_eq!(fs::read(original).unwrap(), b"keep");
}

#[tokio::test]
async fn provider_staging_is_never_copied_a_second_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = TransferJobStore::new(dir.path().join("jobs"));
    let original = dir.path().join("provider");
    fs::write(&original, b"one copy").unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    store
        .import_prepared_file(
            &mut job,
            &original,
            "name".into(),
            LocalSourceOrigin::ContentUriStaging,
        )
        .await
        .unwrap();
    fs::remove_file(original).unwrap();
    assert!(!store.seal_saved_for_outbox(&mut job).await.unwrap());
    assert!(
        !store
            .job_path(job.job_id())
            .with_extension("cache")
            .exists()
    );
    job.source_for_sealed_entry(0)
        .unwrap()
        .open()
        .await
        .unwrap();
}
