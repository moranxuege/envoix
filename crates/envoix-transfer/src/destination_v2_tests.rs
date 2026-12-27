use super::*;
use crate::test_support::{FILE_BYTES, offer};
use tempfile::tempdir;

fn request(target_directory: PathBuf) -> DestinationRequestV2 {
    DestinationRequestV2 {
        target_directory,
        copy_staging_directory: None,
        decision: DestinationDecisionV2::UseDirectSave,
        target_allocatable_bytes: Some(POST_SAVE_RESERVE_BYTES * 4),
        staging_allocatable_bytes: None,
        stable_object_identity: true,
        exceptional_transfer_approved: false,
        preplanned_root_names: None,
    }
}

#[tokio::test]
async fn planning_reserves_keep_both_name_without_overwriting() {
    let temporary = tempdir().unwrap();
    let target = temporary.path().join("received");
    fs::create_dir_all(&target).await.unwrap();
    fs::write(target.join("report.txt"), b"different")
        .await
        .unwrap();

    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(target.clone()))
        .await
        .unwrap();
    assert_eq!(plan.mode, DestinationModeV2::DirectSave);
    assert_eq!(plan.root_plans[0].planned_name, "report (1).txt");
    let target = fs::canonicalize(target).await.unwrap();
    assert_eq!(
        plan.target_path_for_root(0).unwrap(),
        target.join("report (1).txt")
    );
    let accept = plan.create_initial_accept(&offer).unwrap();
    assert_eq!(
        accept.entry_plans[0].disposition,
        EntryDispositionV2::ReceivePayload
    );
}

#[tokio::test]
async fn platform_preplanned_root_name_is_frozen_into_accept() {
    let temporary = tempdir().unwrap();
    let target = temporary.path().join("received");
    fs::create_dir_all(&target).await.unwrap();
    let offer = offer();
    let mut destination = request(target);
    destination.preplanned_root_names = Some(vec![RootPlanV2 {
        root_id: 0,
        planned_name: "report (7).txt".into(),
    }]);

    let plan = DestinationWritePlanV2::create(&offer, destination)
        .await
        .unwrap();
    let accept = plan.create_initial_accept(&offer).unwrap();

    assert_eq!(plan.root_plans, accept.root_plans);
    assert_eq!(accept.root_plans[0].planned_name, "report (7).txt");
}

#[tokio::test]
async fn late_collision_fails_without_changing_the_accepted_name() {
    let temporary = tempdir().unwrap();
    let target = temporary.path().join("received");
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(target.clone()))
        .await
        .unwrap();
    let accepted_name = plan.root_plans[0].planned_name.clone();
    let mut destination = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
        .await
        .unwrap();
    let verified = stage_test_file(&mut destination, &offer.manifest, 0).await;
    fs::write(target.join(&accepted_name), b"external")
        .await
        .unwrap();
    let error = destination
        .commit_job(&offer.manifest, &[verified])
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ManifestV2DataError::Destination(DestinationPlanErrorV2::DestinationContended)
    ));
    assert_eq!(destination.plan().plan_revision, plan.plan_revision);
    assert_eq!(destination.plan().root_plans, plan.root_plans);
    assert_eq!(
        fs::read(target.join(accepted_name)).await.unwrap(),
        b"external"
    );
}

#[tokio::test]
async fn identical_root_file_is_advertised_as_stable_reuse() {
    let temporary = tempdir().unwrap();
    let target = temporary.path().join("received");
    fs::create_dir_all(&target).await.unwrap();
    fs::write(target.join("report.txt"), FILE_BYTES)
        .await
        .unwrap();
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(target))
        .await
        .unwrap();
    let accept = plan.create_initial_accept(&offer).unwrap();
    assert_eq!(
        accept.entry_plans[0].disposition,
        EntryDispositionV2::ReuseExisting
    );
}

#[tokio::test]
async fn durable_plan_round_trips_and_rejects_changed_destination() {
    let temporary = tempdir().unwrap();
    let target = temporary.path().join("received");
    let other = temporary.path().join("other");
    fs::create_dir_all(&other).await.unwrap();
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(target))
        .await
        .unwrap();
    let store = DestinationPlanStoreV2::new(temporary.path().join("plans"));
    store.save(&plan).await.unwrap();
    assert_eq!(
        store.load(plan.job_id, plan.generation).await.unwrap(),
        Some(plan.clone())
    );
    assert!(matches!(
        plan.validate_resume_request(&offer, &request(other)).await,
        Err(DestinationPlanErrorV2::InvalidEntryState)
    ));
}

#[tokio::test]
async fn capacity_must_be_known_and_leave_post_save_reserve() {
    let temporary = tempdir().unwrap();
    let offer = offer();
    let target = temporary.path().join("received");
    let mut unknown = request(target.clone());
    unknown.target_allocatable_bytes = None;
    assert!(matches!(
        DestinationWritePlanV2::create(&offer, unknown).await,
        Err(DestinationPlanErrorV2::UnknownCapacity)
    ));

    let mut insufficient = request(target);
    insufficient.target_allocatable_bytes = Some(POST_SAVE_RESERVE_BYTES);
    assert!(matches!(
        DestinationWritePlanV2::create(&offer, insufficient).await,
        Err(DestinationPlanErrorV2::InsufficientSpace { .. })
    ));
}

#[test]
fn keep_both_suffix_preserves_file_extensions_but_not_directory_dots() {
    assert_eq!(
        component_with_suffix("report.txt", 1, true),
        "report (1).txt"
    );
    assert_eq!(
        component_with_suffix("Folder.v1", 1, false),
        "Folder.v1 (1)"
    );
    assert_eq!(
        component_with_suffix(".gitignore", 1, true),
        ".gitignore (1)"
    );
    assert!(component_with_suffix(&"界".repeat(85), 9, false).len() <= 255);
}

#[test]
fn resume_space_credits_only_retained_staging_and_reserves_the_final_copy() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let mut manifest = offer().manifest;
    manifest.totals.total_plaintext_bytes = 100 * GIB;
    let retained = 90 * GIB;
    let reserve = POST_SAVE_RESERVE_BYTES;
    let mut budget = request("unused".into());
    for (mode, same, target, staging) in [
        (DestinationModeV2::DirectSave, false, 10 * GIB, None),
        (DestinationModeV2::CopyAfterVerify, true, 110 * GIB, None),
        (
            DestinationModeV2::CopyAfterVerify,
            false,
            100 * GIB,
            Some(10 * GIB),
        ),
    ] {
        budget.target_allocatable_bytes = Some(target + reserve);
        budget.staging_allocatable_bytes = staging.map(|bytes| bytes + reserve);
        validate_space(&manifest, &budget, mode, same, retained).unwrap();
        budget.target_allocatable_bytes = Some(target + reserve - 1);
        assert!(
            matches!(validate_space(&manifest, &budget, mode, same, retained),
            Err(DestinationPlanErrorV2::InsufficientSpace { required, .. }) if required == target + reserve)
        );
        if let Some(staging) = staging {
            budget.target_allocatable_bytes = Some(target + reserve);
            budget.staging_allocatable_bytes = Some(staging + reserve - 1);
            assert!(
                matches!(validate_space(&manifest, &budget, mode, same, retained),
                Err(DestinationPlanErrorV2::InsufficientSpace { required, .. }) if required == staging + reserve)
            );
            budget.staging_allocatable_bytes = None;
            assert!(matches!(
                validate_space(&manifest, &budget, mode, same, retained),
                Err(DestinationPlanErrorV2::UnknownCapacity)
            ));
        }
    }
}

#[test]
fn resume_space_rejects_overcredit_and_checked_sum_overflow() {
    let mut manifest = offer().manifest;
    let budget = request("unused".into());
    assert!(matches!(
        validate_space(
            &manifest,
            &budget,
            DestinationModeV2::DirectSave,
            false,
            manifest.totals.total_plaintext_bytes + 1
        ),
        Err(DestinationPlanErrorV2::InvalidEntryState)
    ));
    manifest.totals.total_plaintext_bytes = u64::MAX;
    for mode in [
        DestinationModeV2::DirectSave,
        DestinationModeV2::CopyAfterVerify,
    ] {
        assert!(matches!(
            validate_space(&manifest, &budget, mode, true, 0),
            Err(DestinationPlanErrorV2::SpaceOverflow)
        ));
    }
}

async fn stage_test_file(
    destination: &mut LocalDestinationProviderV2,
    manifest: &ManifestV2,
    entry_id: u32,
) -> VerifiedEntryV2 {
    let verified = write_test_file(destination, manifest, entry_id).await;
    destination
        .verify_payload(
            &manifest.entries[entry_id as usize],
            verified.final_digest.unwrap(),
        )
        .await
        .unwrap();
    verified
}

async fn write_test_file(
    destination: &mut LocalDestinationProviderV2,
    manifest: &ManifestV2,
    entry_id: u32,
) -> VerifiedEntryV2 {
    let entry = &manifest.entries[entry_id as usize];
    let digest = ContentDigestV2(*blake3::hash(FILE_BYTES).as_bytes());
    let identity = JobGenerationV2 {
        job_id: manifest.job_id,
        generation: manifest.generation,
    };
    destination
        .begin_entry(
            entry,
            EntryStartV2 {
                identity,
                entry_id: entry.entry_id,
                encoding: envoix_protocol::manifest_v2_frames::EntryEncodingV2::Identity,
                plaintext_block_bytes: FILE_BYTES.len() as u32,
            },
            0,
        )
        .await
        .unwrap();
    destination
        .write_block(
            entry,
            &EntryBlockV2 {
                identity,
                entry_id: entry.entry_id,
                block_index: 0,
                plaintext_offset: 0,
                plaintext_length: FILE_BYTES.len() as u32,
                encoded_bytes: FILE_BYTES.to_vec(),
            },
        )
        .await
        .unwrap();
    VerifiedEntryV2 {
        entry_id,
        final_digest: Some(digest),
        completion_choice: EntryCompletionChoiceV2::PayloadComplete,
    }
}

#[tokio::test]
async fn finalization_rejects_same_length_change_after_verification() {
    let directory = tempdir().unwrap();
    let target = directory.path().join("received");
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(target.clone()))
        .await
        .unwrap();
    let mut destination = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let verified = stage_test_file(&mut destination, &offer.manifest, 0).await;
    let path = destination.root_staging_path(0);
    fs::write(&path, vec![0; FILE_BYTES.len()]).await.unwrap();
    assert!(matches!(
        destination.commit_job(&offer.manifest, &[verified]).await,
        Err(ManifestV2DataError::FinalMismatch)
    ));
    assert!(!target.join("report.txt").exists());
    assert!(path.is_file());
}

#[tokio::test]
async fn finalization_rejects_replaced_reuse_path_even_when_original_handle_is_valid() {
    let directory = tempdir().unwrap();
    let target = directory.path().join("received");
    fs::create_dir(&target).await.unwrap();
    let path = target.join("report.txt");
    fs::write(&path, FILE_BYTES).await.unwrap();
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(target.clone()))
        .await
        .unwrap();
    let mut destination = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let digest = ContentDigestV2(*blake3::hash(FILE_BYTES).as_bytes());
    assert!(
        destination
            .try_choose_reuse(&offer.manifest.entries[0], digest)
            .await
            .unwrap()
    );
    let moved = target.join("moved.txt");
    fs::rename(&path, &moved).await.unwrap();
    let replacement = vec![0; FILE_BYTES.len()];
    fs::write(&path, &replacement).await.unwrap();
    let verified = VerifiedEntryV2 {
        entry_id: 0,
        final_digest: Some(digest),
        completion_choice: EntryCompletionChoiceV2::ReuseChosen,
    };
    assert!(matches!(
        destination.commit_job(&offer.manifest, &[verified]).await,
        Err(ManifestV2DataError::Destination(
            DestinationPlanErrorV2::ReusedObjectLost
        ))
    ));
    assert_eq!(fs::read(path).await.unwrap(), replacement);
    assert_eq!(fs::read(moved).await.unwrap(), FILE_BYTES);
}

#[tokio::test]
async fn finalization_refuses_an_unlisted_child_then_accepts_the_exact_tree() {
    use envoix_protocol::manifest_v2::CompressionPolicyV2;
    let directory = tempdir().unwrap();
    let folder = directory.path().join("folder");
    fs::create_dir(&folder).await.unwrap();
    fs::write(folder.join("report.txt"), FILE_BYTES)
        .await
        .unwrap();
    let mut job = crate::CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
    job.add_local_path(folder).await.unwrap();
    job.prepare_all().await.unwrap();
    let offer = build_manifest_offer_v2(job.seal_for_send().unwrap().clone()).unwrap();
    let target = directory.path().join("received");
    let plan = DestinationWritePlanV2::create(&offer, request(target.clone()))
        .await
        .unwrap();
    let mut destination = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    destination
        .stage_directory(&offer.manifest.entries[0])
        .await
        .unwrap();
    let verified = [
        VerifiedEntryV2 {
            entry_id: 0,
            final_digest: None,
            completion_choice: EntryCompletionChoiceV2::PayloadComplete,
        },
        stage_test_file(&mut destination, &offer.manifest, 1).await,
    ];
    let extra = destination.root_staging_path(0).join("unlisted.txt");
    fs::write(&extra, b"not in the job").await.unwrap();
    assert!(matches!(
        destination.commit_job(&offer.manifest, &verified).await,
        Err(ManifestV2DataError::FinalMismatch)
    ));
    assert!(!target.join("folder").exists());
    fs::remove_file(extra).await.unwrap();
    destination
        .commit_job(&offer.manifest, &verified)
        .await
        .unwrap();
    assert_eq!(
        fs::read(target.join("folder/report.txt")).await.unwrap(),
        FILE_BYTES
    );
}

#[tokio::test]
async fn finalization_streaming_digest_does_not_bless_a_late_rewrite() {
    let directory = tempdir().unwrap();
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(directory.path().join("received")))
        .await
        .unwrap();
    let mut provider = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let verified = write_test_file(&mut provider, &offer.manifest, 0).await;
    let path = provider.root_staging_path(0);
    fs::write(&path, vec![0; FILE_BYTES.len()]).await.unwrap();
    let err = provider
        .verify_payload(&offer.manifest.entries[0], verified.final_digest.unwrap())
        .await;
    assert!(
        err.is_err()
            || provider
                .commit_job(&offer.manifest, &[verified])
                .await
                .is_err()
    );
    assert!(path.exists());
}

#[tokio::test]
async fn finalization_adopts_only_unchanged_content_after_a_rename_crash() {
    for direct in [true, false] {
        let directory = tempdir().unwrap();
        let target = directory.path().join("received");
        let offer = offer();
        let plan = finalization_plan(&offer, directory.path(), direct).await;
        let mut provider = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
            .await
            .unwrap();
        let verified = [stage_test_file(&mut provider, &offer.manifest, 0).await];
        let source = provider
            .prepare_finalization_source(0, &verified)
            .await
            .unwrap();
        let digest = root_content_digest(&offer.manifest, &verified, 0).unwrap();
        let identity = object_identity(&source, digest, true).await.unwrap();
        provider.persist_new_save_intent(0, identity).await.unwrap();
        provider.finalize_root_source(0, &source).await.unwrap();
        drop(provider);
        let path = target.join("report.txt");
        fs::write(&path, vec![0; FILE_BYTES.len()]).await.unwrap();
        let mut resumed = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
            .await
            .unwrap();
        assert!(matches!(
            resumed.commit_job(&offer.manifest, &verified).await,
            Err(ManifestV2DataError::Destination(
                DestinationPlanErrorV2::DestinationContended
            ))
        ));
        assert_eq!(fs::read(&path).await.unwrap(), vec![0; FILE_BYTES.len()]);
        fs::write(&path, FILE_BYTES).await.unwrap();
        resumed
            .commit_job(&offer.manifest, &verified)
            .await
            .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), FILE_BYTES);
    }
}

async fn finalization_plan(
    offer: &ManifestOfferV2,
    directory: &Path,
    direct: bool,
) -> DestinationWritePlanV2 {
    let mut req = request(directory.join("received"));
    if !direct {
        req.decision = DestinationDecisionV2::ContinueWithCopyAfterVerify;
        req.copy_staging_directory = Some(directory.join("copy"));
        req.staging_allocatable_bytes = req.target_allocatable_bytes;
    }
    DestinationWritePlanV2::create(offer, req).await.unwrap()
}

#[tokio::test]
async fn finalization_recovers_a_repaired_staging_object_or_a_damaged_local_copy() {
    for direct in [true, false] {
        let directory = tempdir().unwrap();
        let offer = offer();
        let plan = finalization_plan(&offer, directory.path(), direct).await;
        let mut provider = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
            .await
            .unwrap();
        let verified = [stage_test_file(&mut provider, &offer.manifest, 0).await];
        let source = provider
            .prepare_finalization_source(0, &verified)
            .await
            .unwrap();
        let digest = root_content_digest(&offer.manifest, &verified, 0).unwrap();
        let identity = object_identity(&source, digest, true).await.unwrap();
        provider.persist_new_save_intent(0, identity).await.unwrap();
        drop(provider);
        let mut resumed = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
            .await
            .unwrap();
        if direct {
            fs::rename(&source, directory.path().join("old-private-root"))
                .await
                .unwrap();
            stage_test_file(&mut resumed, &offer.manifest, 0).await;
        } else {
            fs::write(&source, vec![0; FILE_BYTES.len()]).await.unwrap();
        }
        resumed
            .commit_job(&offer.manifest, &verified)
            .await
            .unwrap();
        let final_path = plan.target_path_for_root(0).unwrap();
        assert_eq!(fs::read(final_path).await.unwrap(), FILE_BYTES);
    }
}

#[tokio::test]
async fn finalization_uses_only_a_current_stamp_for_direct_save() {
    for stable in [true, false] {
        let directory = tempdir().unwrap();
        let offer = offer();
        let mut req = request(directory.path().join("received"));
        req.stable_object_identity = stable;
        let plan = DestinationWritePlanV2::create(&offer, req).await.unwrap();
        let mut provider = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
            .await
            .unwrap();
        let verified = [stage_test_file(&mut provider, &offer.manifest, 0).await];
        let path = provider.root_staging_path(0);
        let revision = Revision::of(&fs::metadata(&path).await.unwrap());
        let reusable = stable
            && revision
                .stamp(
                    offer.structural_digest,
                    0,
                    verified[0].final_digest.unwrap().0,
                )
                .is_some();
        assert_eq!(provider.verified_stamps.contains_key(&0), reusable);
        provider
            .commit_job(&offer.manifest, &verified)
            .await
            .unwrap();
        assert_eq!(
            provider.finalization_rehash_bytes.load(Ordering::Relaxed),
            if reusable { 0 } else { FILE_BYTES.len() as u64 }
        );
    }
}
