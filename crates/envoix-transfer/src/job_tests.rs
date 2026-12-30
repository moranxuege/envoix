use super::*;
use envoix_protocol::manifest_v2::encode_manifest_offer_v2;
use tempfile::tempdir;

#[tokio::test]
async fn multiple_roots_are_paginated_hashed_and_sealed_immutably() {
    let temporary = tempdir().unwrap();
    let first_root = temporary.path().join("First");
    let second_root = temporary.path().join("Second");
    fs::create_dir_all(first_root.join("Empty")).await.unwrap();
    fs::create_dir_all(second_root.join("Nested"))
        .await
        .unwrap();
    fs::write(first_root.join("alpha.txt"), b"alpha")
        .await
        .unwrap();
    fs::write(second_root.join("Nested/beta.txt"), b"beta")
        .await
        .unwrap();

    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    job.add_local_path(first_root.clone()).await.unwrap();
    job.add_local_path(second_root).await.unwrap();
    job.prepare_all().await.unwrap();

    assert_eq!(
        job.inventory_summary(),
        InventorySummary {
            root_count: 2,
            file_count: 2,
            directory_count: 4,
            total_plaintext_bytes: 9,
            warning_count: 0,
        }
    );
    let roots = job.list_roots();
    assert_eq!(
        roots
            .iter()
            .map(|root| root.name.as_str())
            .collect::<Vec<_>>(),
        ["First", "Second"]
    );

    let first_page = job.list_children(roots[0].item_id, None, 1).unwrap();
    assert_eq!(first_page.items.len(), 1);
    let cursor = first_page.next_cursor.unwrap();
    assert_eq!(
        job.list_children(roots[0].item_id, Some(cursor), 8)
            .unwrap()
            .items
            .len(),
        1
    );

    let file_ids = job
        .inventory
        .iter()
        .filter(|entry| entry.kind == ManifestEntryKindV2::RegularFile)
        .map(|entry| entry.item_id)
        .collect::<Vec<_>>();
    for item_id in file_ids {
        job.hash_entry(item_id).await.unwrap();
    }
    assert!(matches!(
        job.list_children(roots[0].item_id, Some(cursor), 8),
        Err(TransferJobError::StaleInventoryCursor { .. })
    ));

    let manifest = job.seal_for_send().unwrap().clone();
    assert_eq!(manifest.roots.len(), 2);
    assert!(
        manifest
            .entries
            .iter()
            .filter(|entry| entry.kind == ManifestEntryKindV2::RegularFile)
            .all(|entry| matches!(entry.content_digest, EntryContentDigestV2::Known(_)))
    );
    assert!(matches!(
        job.set_compression_policy(CompressionPolicyV2::Always),
        Err(TransferJobError::SealedMutation)
    ));

    let store = TransferJobStore::new(temporary.path().join("jobs"));
    store.save(&job).await.unwrap();
    let restored = store.load(job.job_id()).await.unwrap().unwrap();
    assert_eq!(restored.manifest(), Some(&manifest));

    let alpha_entry = manifest
        .entries
        .iter()
        .find(|entry| entry.component == "alpha.txt")
        .unwrap();
    let source = restored
        .source_for_sealed_entry(alpha_entry.entry_id)
        .unwrap();
    fs::write(first_root.join("alpha.txt"), b"changed")
        .await
        .unwrap();
    assert!(matches!(
        source.verify_unchanged().await,
        Err(TransferJobError::SourceChanged)
    ));
}

#[tokio::test]
async fn overlapping_user_selections_collapse_to_one_canonical_root() {
    let temporary = tempdir().unwrap();
    let folder = temporary.path().join("Folder");
    let child = folder.join("file.txt");
    fs::create_dir_all(&folder).await.unwrap();
    fs::write(&child, b"content").await.unwrap();

    let mut child_first = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    let child_id = child_first
        .add_local_path(child.clone())
        .await
        .unwrap()
        .root_item_id;
    let parent = child_first.add_local_path(folder.clone()).await.unwrap();
    assert_eq!(parent.removed_covered_roots, vec![child_id]);
    child_first.prepare_all().await.unwrap();
    assert_eq!(child_first.inventory_summary().root_count, 1);

    let mut parent_first = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    let parent = parent_first.add_local_path(folder).await.unwrap();
    let folded = parent_first.add_local_path(child).await.unwrap();
    assert!(folded.folded_into_existing_selection);
    assert_eq!(folded.root_item_id, parent.root_item_id);
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn rejected_linked_state_write_keeps_the_saved_draft_and_other_files_intact() {
    let dir = tempdir().unwrap();
    let store = TransferJobStore::new(dir.path().join("jobs"));
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    store.save(&job).await.unwrap();
    let path = store.temporary_job_path(job.job_id());
    let other = dir.path().join("other");
    fs::write(&other, b"original bytes").await.unwrap();
    job.add_local_path(other.clone()).await.unwrap();
    job.prepare_all().await.unwrap();
    fs::hard_link(&other, &path).await.unwrap();
    let saved = store.save(&job).await;
    assert!(saved.is_err());
    assert_eq!(fs::read(&other).await.unwrap(), b"original bytes");
    let prior = store.load(job.job_id()).await.unwrap().unwrap();
    assert!(prior.list_roots().is_empty());
    fs::remove_file(&path).await.unwrap();
    // A regular interrupted write is recoverable on the next attempt.
    fs::write(&path, vec![0; 4096]).await.unwrap();
    store.save(&job).await.unwrap();
    let current = store.load(job.job_id()).await.unwrap().unwrap();
    assert_eq!(current.list_roots().len(), 1);
}

#[tokio::test]
async fn committed_removal_survives_a_busy_artifact_and_retries_on_restore() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("shared.bin");
    fs::write(&source, b"keep").await.unwrap();
    let store = TransferJobStore::new(dir.path().join("jobs"));
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    store
        .import_prepared_file(
            &mut job,
            &source,
            "shared.bin".into(),
            LocalSourceOrigin::ShareStaging,
        )
        .await
        .unwrap();
    let id = job.selections[0].root_item_id;
    let staged = job.selections[0].path.clone();
    let held = dir.path().join("held");
    fs::rename(&staged, &held).await.unwrap();
    fs::create_dir(&staged).await.unwrap();
    store
        .apply_source_decision(&mut job, id, SourceDecision::RemoveSelection)
        .await
        .unwrap();
    assert!(job.selections.is_empty());
    assert!(staged.is_dir());
    let mut restored = store.load(job.job_id()).await.unwrap().unwrap();
    assert!(restored.selections.is_empty());
    assert_eq!(restored.cleanup_pending, std::slice::from_ref(&staged));
    fs::remove_dir(&staged).await.unwrap();
    fs::rename(&held, &staged).await.unwrap();
    store
        .reconcile_pending_cleanup(&mut restored)
        .await
        .unwrap();
    assert!(!staged.exists());
    assert_eq!(fs::read(&source).await.unwrap(), b"keep");
    let current = store.load(job.job_id()).await.unwrap().unwrap();
    assert!(current.cleanup_pending.is_empty());
}

#[tokio::test]
async fn exact_digest_stops_after_one_extra_byte_and_rejects_short_files() {
    use crate::local_file::hash_exact;

    let mut growing = b"growth".as_slice();
    assert_eq!(hash_exact(&mut growing, 2).await.unwrap(), None);
    assert_eq!(growing, b"wth");
    assert_eq!(hash_exact(&mut b"abc".as_slice(), 4).await.unwrap(), None);
    for bytes in [Vec::new(), vec![3; HASH_READ_BUFFER_BYTES + 1]] {
        let expected = ContentDigestV2(*blake3::hash(&bytes).as_bytes());
        assert_eq!(
            hash_exact(&mut bytes.as_slice(), bytes.len() as u64)
                .await
                .unwrap(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn staged_copy_stops_at_the_prepared_size_if_the_open_file_grows() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("growing");
    fs::write(&path, b"first").await.unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    job.add_local_path(path.clone()).await.unwrap();
    job.prepare_all().await.unwrap();
    job.seal_for_send().unwrap();
    let prepared = job.source_for_sealed_entry(0).unwrap();
    let opened = prepared.open().await.unwrap();
    let mut append = fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await
        .unwrap();
    append.write_all(b" trailing bytes").await.unwrap();
    append.flush().await.unwrap();
    drop(append);
    let copy = dir.path().join("copy");
    let mut target = fs::File::create_new(&copy).await.unwrap();
    assert!(matches!(
        prepared.copy_staged(opened, &mut target).await,
        Err(TransferJobError::SourceChanged)
    ));
    drop(target);
    assert_eq!(fs::read(&copy).await.unwrap(), b"first");

    let store_dir = dir.path().join("store");
    let store = TransferJobStore::new(&store_dir);
    assert!(matches!(
        store
            .import_staged_file(
                &mut job,
                &path,
                "share".into(),
                LocalSourceOrigin::ShareStaging
            )
            .await,
        Err(TransferJobError::SealedMutation)
    ));
    assert!(!fs::try_exists(store_dir).await.unwrap());
}

#[tokio::test]
async fn durable_bindings_must_agree_with_inventory_sizes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("payload");
    fs::write(&path, b"bytes").await.unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    job.add_local_path(path).await.unwrap();
    job.prepare_all().await.unwrap();
    job.validate_durable().unwrap();
    job.source_bindings
        .values_mut()
        .next()
        .unwrap()
        .fingerprint
        .plaintext_size += 1;
    assert!(matches!(
        job.validate_durable(),
        Err(TransferJobError::InvalidRecord(_))
    ));
}

#[tokio::test]
async fn store_owned_staging_is_deleted_only_after_remove_is_persisted() {
    let temporary = tempdir().unwrap();
    let source = temporary.path().join("share.bin");
    fs::write(&source, b"shared").await.unwrap();
    let store = TransferJobStore::new(temporary.path().join("jobs"));
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    let added = store
        .import_staged_file(
            &mut job,
            &source,
            "share.bin".into(),
            LocalSourceOrigin::ShareStaging,
        )
        .await
        .unwrap();
    let staged = job.selections[0].path.clone();
    assert!(fs::try_exists(&staged).await.unwrap());
    job.prepare_all().await.unwrap();
    store.save(&job).await.unwrap();

    store
        .apply_source_decision(
            &mut job,
            added.root_item_id,
            SourceDecision::RemoveSelection,
        )
        .await
        .unwrap();
    assert!(!fs::try_exists(&staged).await.unwrap());
    assert!(
        store
            .load(job.job_id())
            .await
            .unwrap()
            .unwrap()
            .source_selections()
            .is_empty()
    );
}

#[tokio::test]
async fn inaccessible_source_requires_an_explicit_user_decision() {
    let temporary = tempdir().unwrap();
    let missing = temporary.path().join("missing.txt");
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    let root = job
        .add_local_path(missing.clone())
        .await
        .unwrap()
        .root_item_id;
    job.prepare_all().await.unwrap();
    assert_eq!(job.lifecycle(), JobLifecycle::NeedsSourceDecision);
    assert!(matches!(
        job.seal_for_send(),
        Err(TransferJobError::UnresolvedSourceDecision)
    ));

    fs::write(&missing, b"restored").await.unwrap();
    job.resolve_source_decision(
        root,
        SourceDecision::Reauthorize {
            local_path: missing,
        },
    )
    .unwrap();
    job.prepare_selection(root).await.unwrap();
    assert_eq!(job.lifecycle(), JobLifecycle::ReadyToSend);
}

#[tokio::test]
async fn decomposed_filesystem_names_are_sealed_as_unicode_nfc() {
    let temporary = tempdir().unwrap();
    let folder = temporary.path().join("Unicode");
    fs::create_dir_all(&folder).await.unwrap();
    let decomposed = "re\u{301}sume\u{301}.txt";
    let normalized = "résumé.txt";
    fs::write(folder.join(decomposed), b"unicode content")
        .await
        .unwrap();

    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    job.add_local_path(folder).await.unwrap();
    job.prepare_all().await.unwrap();
    let entry_id = {
        let manifest = job.seal_for_send().unwrap();
        let entry = manifest
            .entries
            .iter()
            .find(|entry| entry.kind == ManifestEntryKindV2::RegularFile)
            .unwrap();
        assert_eq!(entry.component, normalized);
        assert!(unicode_normalization::is_nfc(&entry.component));
        entry.entry_id
    };
    job.source_for_sealed_entry(entry_id)
        .unwrap()
        .verify_unchanged()
        .await
        .unwrap();
}

#[tokio::test]
async fn provider_batch_matches_individual_adds_with_overlapping_roots_and_issues() {
    let temp = tempdir().unwrap();
    let folder = temp.path().join("album");
    let child = folder.join("photo.jpg");
    let other = temp.path().join("photo.jpg");
    fs::create_dir(&folder).await.unwrap();
    fs::write(&child, b"in album").await.unwrap();
    fs::write(&other, b"outside").await.unwrap();
    let origin = LocalSourceOrigin::ContentUriStaging;
    let missing = ProviderSourceIssue {
        relative_components: vec!["missing.jpg".into()],
        kind: SourceIssueKind::Unavailable,
    };
    let inputs = [
        (child.clone(), "photo.jpg", vec![]),
        (folder, "album", vec![missing]),
        (child, "photo.jpg", vec![]),
        (other, "photo.jpg", vec![]),
    ];
    let mut serial = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    let mut together = serial.clone();
    {
        let mut batch = together.provider_batch();
        for (path, name, issues) in inputs {
            let expected = serial
                .add_provider_path(path.clone(), name.into(), origin, issues.clone())
                .await
                .unwrap();
            let actual = batch.add(path, name.into(), origin, issues).await.unwrap();
            assert_eq!(actual, expected);
        }
    }
    together.validate_durable().unwrap();
    assert_eq!(together.inventory_summary().file_count, 2);
    assert_eq!(together.inventory_summary().root_count, 2);
    assert_eq!(together.source_selections()[0].issues.len(), 1);
    together.updated_unix_ms = serial.updated_unix_ms;
    assert_eq!(
        serde_json::to_value(&together).unwrap(),
        serde_json::to_value(&serial).unwrap()
    );
}

#[tokio::test]
async fn staged_provider_names_are_normalized_before_validation() {
    let temporary = tempdir().unwrap();
    let source = temporary.path().join("provider-source");
    fs::write(&source, b"provider bytes").await.unwrap();
    let store = TransferJobStore::new(temporary.path().join("jobs"));
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();

    store
        .import_staged_file(
            &mut job,
            &source,
            "re\u{301}sume\u{301}.txt".into(),
            LocalSourceOrigin::ContentUriStaging,
        )
        .await
        .unwrap();
    job.prepare_all().await.unwrap();

    assert_eq!(job.list_roots()[0].name, "résumé.txt");
}

#[test]
fn canonical_sibling_name_collisions_become_a_source_issue() {
    let canonical = vec!["résumé.txt".to_string()];
    let mut children = vec![
        (PathBuf::from("first"), canonical.clone(), None),
        (PathBuf::from("second"), canonical.clone(), None),
        (PathBuf::from("other"), vec!["other.txt".to_string()], None),
    ];
    let mut issues = Vec::new();

    remove_component_collisions(&mut children, &mut issues);

    assert_eq!(children.len(), 1);
    assert_eq!(children[0].1, vec!["other.txt"]);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].relative_components, canonical);
    assert_eq!(issues[0].kind, SourceIssueKind::InvalidName);
}

#[test]
fn long_nested_offer_defers_digests_only_when_needed_to_fit() {
    let mut manifest = crate::test_support::offer().manifest;
    let file = manifest.entries[0].clone();
    let root = &mut manifest.entries[0];
    root.kind = ManifestEntryKindV2::Directory;
    root.plaintext_size = 0;
    root.content_digest = EntryContentDigestV2::Deferred;
    let directory = root.clone();
    manifest.entries.push(ManifestEntryV2 {
        entry_id: 1,
        parent_entry_id: Some(0),
        component: "d".repeat(200),
        ..directory
    });
    for id in 2..MAX_MANIFEST_V2_ENTRIES as u32 {
        manifest.entries.push(ManifestEntryV2 {
            entry_id: id,
            parent_entry_id: Some(1),
            component: format!("{id:0174}"),
            ..file.clone()
        });
    }
    manifest.totals.directory_count = 2;
    manifest.totals.file_count = MAX_MANIFEST_V2_ENTRIES as u32 - 2;
    manifest.totals.total_plaintext_bytes =
        u64::from(manifest.totals.file_count) * file.plaintext_size;
    assert!(matches!(
        encode_manifest_offer_v2(&manifest),
        Err(ManifestV2CodecError::EncodedOfferTooLarge)
    ));
    let mut prefixed = b"existing envelope".to_vec();
    assert!(matches!(
        append_manifest_offer_v2(&manifest, &mut prefixed),
        Err(ManifestV2CodecError::EncodedOfferTooLarge)
    ));
    assert_eq!(prefixed, b"existing envelope");
    let sealed = SealedTransferJob::encode(manifest).unwrap();
    assert!(
        sealed
            .manifest
            .entries
            .iter()
            .all(|entry| entry.content_digest == EntryContentDigestV2::Deferred)
    );
    assert_eq!(
        encode_manifest_offer_v2(&sealed.manifest).unwrap(),
        sealed.offer_bytes
    );
}

#[tokio::test]
async fn snapshot_hashes_across_buffers_without_changing_a_sealed_offer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data");
    let mut bytes = vec![1; HASH_READ_BUFFER_BYTES + 9];
    bytes[HASH_READ_BUFFER_BYTES..].fill(2);
    fs::write(&path, &bytes).await.unwrap();
    let digest = ContentDigestV2(*blake3::hash(&bytes).as_bytes());
    for already_sealed in [false, true] {
        let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
        job.add_local_path(path.clone()).await.unwrap();
        job.prepare_all().await.unwrap();
        if already_sealed {
            job.seal_for_send().unwrap();
        }
        let original = job.structural_digest();
        let cache = dir.path().join(already_sealed.to_string());
        fs::create_dir(&cache).await.unwrap();
        job.snapshot_files(&cache).await.unwrap();
        if already_sealed {
            assert_eq!(job.structural_digest(), original);
            assert_eq!(
                job.manifest().unwrap().entries[0].content_digest,
                EntryContentDigestV2::Deferred
            );
        } else {
            assert_eq!(
                job.seal_for_send().unwrap().entries[0].content_digest,
                EntryContentDigestV2::Known(digest)
            );
        }
        let source = job.source_for_sealed_entry(0).unwrap();
        assert_eq!(source.expected_digest, Some(digest));
        assert_eq!(source.hash().await.unwrap(), digest);
    }
}

#[tokio::test]
async fn sealed_sources_preserve_selection_order_after_repreparation_and_reload() {
    let dir = tempdir().unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    for name in ["first", "second", "third"] {
        let path = dir.path().join(name);
        fs::create_dir(&path).await.unwrap();
        fs::write(path.join("same.txt"), name).await.unwrap();
        job.add_local_path(path).await.unwrap();
    }
    let first = job.selections[0].root_item_id;
    job.prepare_all().await.unwrap();
    job.prepare_selection(first).await.unwrap();
    assert_ne!(job.inventory[0].root_item_id, first);
    let manifest = job.seal_for_send().unwrap().clone();
    let bytes = serde_json::to_vec(&job).unwrap();
    let restored: CanonicalTransferJob = serde_json::from_slice(&bytes).unwrap();
    for current in [&job, &restored] {
        current.validate_durable().unwrap();
        for root in &manifest.roots {
            let source = current
                .source_for_sealed_entry(root.root_entry_id + 1)
                .unwrap();
            assert_eq!(
                fs::read_to_string(source.path).await.unwrap(),
                root.requested_name
            );
            assert!(matches!(
                current.source_for_sealed_entry(root.root_entry_id),
                Err(TransferJobError::NotRegularFile)
            ));
        }
        assert!(matches!(
            current.source_for_sealed_entry(u32::MAX),
            Err(TransferJobError::UnknownItem(_))
        ));
        assert_eq!(serde_json::to_vec(current).unwrap(), bytes);
    }
}

#[tokio::test]
async fn sealed_sources_reject_inventory_permutations_that_disagree_with_the_offer() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a"), b"1").await.unwrap();
    fs::write(dir.path().join("b"), b"2").await.unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    job.add_local_path(dir.path().to_owned()).await.unwrap();
    job.prepare_all().await.unwrap();
    job.seal_for_send().unwrap();
    job.inventory.swap(1, 2);
    let restored: CanonicalTransferJob =
        serde_json::from_slice(&serde_json::to_vec(&job).unwrap()).unwrap();
    assert!(matches!(
        restored.validate_durable(),
        Err(TransferJobError::InvalidRecord(_))
    ));
}

#[tokio::test]
async fn sealed_sources_can_be_canceled_and_persisted_without_mutating_the_offer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("item");
    fs::write(&path, b"contents").await.unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    job.add_local_path(path).await.unwrap();
    job.prepare_all().await.unwrap();
    job.seal_for_send().unwrap();
    let original = job.sealed_offer_bytes().unwrap().to_vec();
    job.cancel().unwrap();
    job.cancel().unwrap();
    let store = TransferJobStore::new(dir.path().join("jobs"));
    store.save(&job).await.unwrap();
    let restored = store.load(job.job_id()).await.unwrap().unwrap();
    assert_eq!(restored.lifecycle(), JobLifecycle::Canceled);
    assert_eq!(restored.sealed_offer_bytes(), Some(original.as_slice()));
    assert!(restored.manifest().is_some());
    assert!(restored.sendable_manifest().is_none());
    assert!(matches!(
        restored.source_for_sealed_entry(0),
        Err(TransferJobError::PreparationIncomplete)
    ));
}

#[tokio::test]
async fn sealed_sources_restore_1024_files_across_roots_with_repeated_names() {
    const ROOTS: usize = 128;
    const CHILDREN: usize = 8;
    let dir = tempdir().unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    for root in 0..ROOTS {
        let path = dir.path().join(format!("root-{root}"));
        std::fs::create_dir(&path).unwrap();
        for child in 0..CHILDREN {
            std::fs::write(path.join(format!("item-{child}.txt")), [child as u8]).unwrap();
        }
        job.add_local_path(path).await.unwrap();
    }
    job.prepare_all().await.unwrap();
    job.seal_for_send().unwrap();
    let encoded = serde_json::to_vec(&job).unwrap();
    let restored: CanonicalTransferJob = serde_json::from_slice(&encoded).unwrap();
    let sealed = restored.sealed.as_ref().unwrap();
    assert!(sealed.source_positions.get().is_none());
    restored.validate_durable().unwrap();
    let positions = sealed.source_positions.get().unwrap();
    assert_eq!(positions.len(), ROOTS * (CHILDREN + 1));
    let mut files = 0;
    for entry in &sealed.manifest.entries {
        if entry.kind == ManifestEntryKindV2::RegularFile {
            let file = restored.source_for_sealed_entry(entry.entry_id).unwrap();
            assert_eq!(file.path.file_name().unwrap(), entry.component.as_str());
            assert_eq!(
                file.path.parent().unwrap().file_name().unwrap(),
                format!("root-{}", entry.root_id).as_str()
            );
            files += 1;
        }
    }
    assert_eq!(files, ROOTS * CHILDREN);
    assert_eq!(serde_json::to_vec(&restored).unwrap(), encoded);
}

#[tokio::test]
async fn prepare_all_recovers_an_interrupted_selection_without_rebuilding_ready_roots() {
    let dir = tempdir().unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    for name in ["one", "two", "three"] {
        let path = dir.path().join(name);
        fs::write(&path, name).await.unwrap();
        job.add_local_path(path).await.unwrap();
    }
    let ready = job.selections[1].root_item_id;
    job.prepare_selection(ready).await.unwrap();
    let ready_id = job.list_roots()[0].item_id;
    let digest = job.hash_entry(ready_id).await.unwrap();
    let revision = job.selection_revision();
    job.selections[0].state = SourceSelectionState::Enumerating;
    let mut restored: CanonicalTransferJob =
        serde_json::from_slice(&serde_json::to_vec(&job).unwrap()).unwrap();
    restored.prepare_all().await.unwrap();
    assert_eq!(restored.lifecycle(), JobLifecycle::ReadyToSend);
    assert_eq!(restored.selection_revision(), revision + 2);
    assert_eq!(restored.content_digest_for_item(ready_id), Some(digest));
    let roots = restored.list_roots();
    assert_eq!(
        roots
            .iter()
            .map(|root| root.name.as_str())
            .collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
    for root in roots {
        restored.prepare_selection(root.root_item_id).await.unwrap();
        assert_eq!(restored.get_item(root.item_id).unwrap().name, root.name);
    }
    restored.seal_for_send().unwrap();
    restored.validate_durable().unwrap();
}

#[tokio::test]
async fn oversized_directory_stops_at_its_boundary_before_sorting_a_partial_listing() {
    let dir = tempdir().unwrap();
    for name in ["one", "two", "three"] {
        fs::write(dir.path().join(name), name).await.unwrap();
    }
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    job.add_local_path(dir.path().to_owned()).await.unwrap();
    let selection = &job.selections[0];
    let exact = enumerate_local_selection(
        selection,
        job.job_id,
        job.schema_version,
        &mut HashSet::new(),
        4,
    )
    .await;
    assert_eq!(exact.entries.len(), 4);
    assert!(exact.issues.is_empty());
    let short = enumerate_local_selection(
        selection,
        job.job_id,
        job.schema_version,
        &mut HashSet::new(),
        3,
    )
    .await;
    assert_eq!(
        short.entries.len(),
        1,
        "only the parent was fully enumerated"
    );
    assert_eq!(short.issues.len(), 1);
    assert_eq!(short.issues[0].kind, SourceIssueKind::EntryLimit);
    assert!(short.issues[0].relative_components.is_empty());

    // A child directory must also reserve room for its unsent siblings.
    let first = dir.path().join("a");
    fs::create_dir(&first).await.unwrap();
    fs::write(first.join("nested"), b"bytes").await.unwrap();
    let queued = enumerate_local_selection(
        selection,
        job.job_id,
        job.schema_version,
        &mut HashSet::new(),
        5,
    )
    .await;
    assert_eq!(queued.entries.len(), 2);
    assert_eq!(queued.issues.len(), 1);
    assert_eq!(queued.issues[0].relative_components, ["a"]);
    assert_eq!(queued.issues[0].kind, SourceIssueKind::EntryLimit);
    let none = enumerate_local_selection(
        selection,
        job.job_id,
        job.schema_version,
        &mut HashSet::new(),
        0,
    )
    .await;
    assert!(none.entries.is_empty());
    assert_eq!(none.issues[0].kind, SourceIssueKind::EntryLimit);
}

#[cfg(unix)]
#[tokio::test]
async fn same_size_same_mtime_replacement_is_rejected_by_every_source_reader() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("current");
    let other = dir.path().join("replacement");
    fs::write(&path, b"original").await.unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    job.add_local_path(path.clone()).await.unwrap();
    job.prepare_all().await.unwrap();
    let id = job.list_roots()[0].item_id;
    let mut sealed = job.clone();
    sealed.seal_for_send().unwrap();
    let store = TransferJobStore::new(dir.path().join("jobs"));
    store.save(&sealed).await.unwrap();
    let source = sealed.source_for_sealed_entry(0).unwrap();
    let opened = source.open().await.unwrap();

    let modified = opened.metadata().await.unwrap().modified().unwrap();
    fs::write(&other, b"replaced").await.unwrap();
    std::fs::File::open(&other)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::rename(&other, &path).await.unwrap();
    assert_eq!(
        fs::metadata(&path).await.unwrap().modified().unwrap(),
        modified
    );
    assert!(matches!(
        source.verify_unchanged().await,
        Err(TransferJobError::SourceChanged)
    ));
    let restored = store.load(sealed.job_id()).await.unwrap().unwrap();
    let rebound = restored.source_for_sealed_entry(0).unwrap();
    assert!(matches!(
        rebound.open().await,
        Err(TransferJobError::SourceChanged)
    ));
    assert!(matches!(
        job.hash_entry(id).await,
        Err(TransferJobError::SourceChanged)
    ));
    assert_eq!(job.content_digest_for_item(id), None);
    let cache = dir.path().join("cache");
    fs::create_dir(&cache).await.unwrap();
    assert!(matches!(
        job.snapshot_files(&cache).await,
        Err(TransferJobError::SourceChanged)
    ));
    assert!(
        fs::read_dir(cache)
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read(path).await.unwrap(), b"replaced");
}

#[tokio::test]
async fn existing_job_fingerprints_survive_reload_without_rewriting_the_offer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("original.txt");
    let bytes = b"queued before the update";
    fs::write(&path, bytes).await.unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    job.add_local_path(path).await.unwrap();
    job.prepare_all().await.unwrap();
    let sealed = job.seal_for_send().unwrap().clone();
    job.schema_version = 1;
    for binding in job.source_bindings.values_mut() {
        binding.fingerprint.canonical_path_digest =
            *blake3::hash(binding.path.as_os_str().as_encoded_bytes()).as_bytes();
    }
    let store = TransferJobStore::new(dir.path().join("jobs"));
    store.save(&job).await.unwrap();
    let mut restored = store.load(job.job_id()).await.unwrap().unwrap();
    let digest = ContentDigestV2(*blake3::hash(bytes).as_bytes());
    assert_eq!(
        restored
            .source_for_sealed_entry(0)
            .unwrap()
            .hash()
            .await
            .unwrap(),
        digest
    );
    let cache = dir.path().join("cache");
    fs::create_dir(&cache).await.unwrap();
    restored.snapshot_files(&cache).await.unwrap();
    assert_eq!(restored.manifest(), Some(&sealed));
    assert_eq!(
        restored
            .source_for_sealed_entry(0)
            .unwrap()
            .hash()
            .await
            .unwrap(),
        digest
    );
    restored.schema_version = u16::MAX;
    assert!(matches!(
        restored.validate_durable(),
        Err(TransferJobError::UnsupportedSchema(_))
    ));
}
