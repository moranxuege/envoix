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
async fn planning_ignores_internal_names_and_rejects_invalid_platform_components() {
    let temporary = tempdir().unwrap();
    let target = temporary.path().join("received");
    let offer = offer();
    for name in ["nested/item", "two\\parts", "..", ".envoix-ledgers-v2"] {
        let mut destination = request(target.clone());
        destination.preplanned_root_names = Some(vec![RootPlanV2 {
            root_id: 0,
            planned_name: name.to_owned(),
        }]);
        assert!(
            matches!(
                DestinationWritePlanV2::create(&offer, destination).await,
                Err(DestinationPlanErrorV2::InvalidEntryState)
            ),
            "{name}"
        );
    }
    for name in [
        ".envoix-ledgers-v2",
        ".Envoix-State-v2",
        ".envoix-copy-staging-v2",
    ] {
        let mut manifest = offer.manifest.clone();
        manifest.entries[0].component = name.to_owned();
        manifest.roots[0].requested_name = name.to_owned();
        let internal = build_manifest_offer_v2(manifest).unwrap();
        let plan = DestinationWritePlanV2::create(&internal, request(temporary.path().join(name)))
            .await
            .unwrap();
        assert_eq!(plan.root_plans[0].planned_name, format!("{name} (1)"));
    }
}

#[tokio::test]
async fn planning_rolls_back_the_entire_batch_on_a_late_reservation_conflict() {
    let temporary = tempdir().unwrap();
    let target = temporary.path().join("received");
    let existing = DestinationWritePlanV2::create(&offer(), request(target.clone()))
        .await
        .unwrap();
    let held = &existing.reservations[0];
    let owner = fs::read(held).await.unwrap();
    let multi = small_roots_offer((reservations::MAX_OPEN_MARKERS + 2) as u32);
    let mut destination = request(target.clone());
    let mut names = multi
        .manifest
        .roots
        .iter()
        .map(|root| RootPlanV2 {
            root_id: root.root_id,
            planned_name: root.requested_name.clone(),
        })
        .collect::<Vec<_>>();
    names
        .last_mut()
        .unwrap()
        .planned_name
        .clone_from(&existing.root_plans[0].planned_name);
    destination.preplanned_root_names = Some(names);
    assert!(matches!(
        DestinationWritePlanV2::create(&multi, destination).await,
        Err(DestinationPlanErrorV2::DestinationContended)
    ));
    assert_eq!(fs::read(held).await.unwrap(), owner);
    assert_eq!(
        std::fs::read_dir(held.parent().unwrap()).unwrap().count(),
        1
    );
    let mut retry = request(target);
    retry.preplanned_root_names = Some(vec![RootPlanV2 {
        root_id: 0,
        planned_name: multi.manifest.roots[0].requested_name.clone(),
    }]);
    DestinationWritePlanV2::create(&small_roots_offer(1), retry)
        .await
        .unwrap();
    assert_eq!(fs::read(held).await.unwrap(), owner);
}

#[tokio::test]
async fn planning_persisted_names_and_reservations_must_correspond_in_order() {
    let temporary = tempdir().unwrap();
    let mut plan = finalization_plan(&small_roots_offer(2), temporary.path(), true).await;
    plan.reservations.swap(0, 1);
    assert!(matches!(
        plan.validate_shape(),
        Err(DestinationPlanErrorV2::InvalidEntryState)
    ));
    plan.reservations.swap(0, 1);
    plan.staging_directory.set_file_name("another-job");
    assert!(matches!(
        plan.validate_shape(),
        Err(DestinationPlanErrorV2::InvalidEntryState)
    ));
}

#[tokio::test]
async fn planning_failed_store_write_frees_names_for_a_new_attempt() {
    let temporary = tempdir().unwrap();
    let offer = small_roots_offer(2);
    let destination = request(temporary.path().join("received"));
    let store = DestinationPlanStoreV2::new(temporary.path().join("plans"));
    let path = store.path(offer.manifest.job_id, offer.manifest.generation);
    fs::create_dir_all(path.with_extension("tmp"))
        .await
        .unwrap();
    assert!(
        store
            .create_and_save(&offer, destination.clone())
            .await
            .is_err()
    );
    assert!(!path.exists());
    fs::remove_dir(path.with_extension("tmp")).await.unwrap();
    let plan = store.create_and_save(&offer, destination).await.unwrap();
    for (root, planned) in offer.manifest.roots.iter().zip(&plan.root_plans) {
        assert_eq!(root.requested_name, planned.planned_name);
    }
    let other_generation = plan.generation + 1;
    fs::copy(&path, store.path(plan.job_id, other_generation))
        .await
        .unwrap();
    assert!(matches!(
        store.load(plan.job_id, other_generation).await,
        Err(DestinationPlanErrorV2::InvalidEntryState)
    ));
    assert_eq!(
        store.load(plan.job_id, plan.generation).await.unwrap(),
        Some(plan)
    );
}

#[tokio::test]
async fn planning_does_not_publish_under_a_replaced_reservation() {
    let temporary = tempdir().unwrap();
    let (manifest, mut provider, verified) = staged_small_roots(temporary.path(), 1).await;
    let marker = provider.plan.reservations[0].clone();
    let destination = provider.plan.target_path_for_root(0).unwrap();
    let other_owner = format!("{}:0", encode_job_id(JobIdV2([0x62; 16])));
    fs::write(&marker, other_owner.as_bytes()).await.unwrap();
    let result = provider.commit_job(&manifest, &verified).await;
    assert!(matches!(
        result,
        Err(ManifestV2DataError::Destination(
            DestinationPlanErrorV2::ReservationLost
        ))
    ));
    assert!(!destination.exists());
    assert_eq!(fs::read(marker).await.unwrap(), other_owner.as_bytes());
}

#[tokio::test]
async fn planning_replaying_a_save_preserves_the_next_jobs_reservation() {
    let temporary = tempdir().unwrap();
    let (manifest, mut provider, verified) = staged_small_roots(temporary.path(), 1).await;
    let marker = provider.plan.reservations[0].clone();
    let results = provider.commit_job(&manifest, &verified).await.unwrap();
    assert!(!marker.exists());
    let other_owner = format!("{}:0", encode_job_id(JobIdV2([0x62; 16])));
    fs::write(&marker, other_owner.as_bytes()).await.unwrap();
    assert_eq!(
        provider.commit_job(&manifest, &verified).await.unwrap(),
        results
    );
    assert_eq!(fs::read(marker).await.unwrap(), other_owner.as_bytes());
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
async fn verified_reuse_needs_only_the_reserve_on_offer_and_resume() {
    for direct in [true, false] {
        let directory = tempdir().unwrap();
        let mut budget = request(directory.path().join("received"));
        budget.target_allocatable_bytes = Some(POST_SAVE_RESERVE_BYTES);
        if !direct {
            budget.decision = DestinationDecisionV2::ContinueWithCopyAfterVerify;
            budget.copy_staging_directory = Some(directory.path().join("copy"));
            budget.staging_allocatable_bytes = budget.target_allocatable_bytes;
        }
        let offer = offer();
        fs::create_dir(&budget.target_directory).await.unwrap();
        let path = budget.target_directory.join("report.txt");
        fs::write(&path, FILE_BYTES).await.unwrap();
        let plan = DestinationWritePlanV2::create(&offer, budget.clone())
            .await
            .unwrap();
        plan.validate_resume_request(&offer, &budget).await.unwrap();
        let accept = plan.create_initial_accept(&offer).unwrap();
        assert_eq!(
            accept.entry_plans[0].disposition,
            EntryDispositionV2::ReuseExisting
        );
        // A reconnect can happen before EntryStart and the durable reuse decision.
        let mut ledger = crate::ReceiverDataPlaneLedgerV2::new(&offer, accept).unwrap();
        let store = crate::ReceiverDataPlaneStoreV2::new(directory.path().join("ledger"));
        store.save(&ledger).await.unwrap();
        let mut provider = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
            .await
            .unwrap();
        provider
            .reconcile_and_admit_resume(&mut ledger, &store, &budget, true)
            .await
            .unwrap();
        assert_eq!(ledger.local_progress(&offer.manifest).unwrap(), 0);

        budget.target_allocatable_bytes = Some(POST_SAVE_RESERVE_BYTES - 1);
        assert!(matches!(
            plan.validate_resume_request(&offer, &budget).await,
            Err(DestinationPlanErrorV2::InsufficientSpace { .. })
        ));
        budget.target_allocatable_bytes = Some(POST_SAVE_RESERVE_BYTES);
        fs::write(&path, vec![0; FILE_BYTES.len()]).await.unwrap();
        assert!(matches!(
            plan.validate_resume_request(&offer, &budget).await,
            Err(DestinationPlanErrorV2::ReusedObjectLost)
        ));
        assert!(matches!(
            provider
                .reconcile_and_admit_resume(&mut ledger, &store, &budget, true)
                .await,
            Err(ManifestV2DataError::Destination(
                DestinationPlanErrorV2::ReusedObjectLost
            ))
        ));
    }
}

#[tokio::test]
async fn same_length_or_unstable_identity_never_earn_reuse_credit() {
    let directory = tempdir().unwrap();
    let mut budget = request(directory.path().join("received"));
    budget.target_allocatable_bytes = Some(POST_SAVE_RESERVE_BYTES);
    fs::create_dir(&budget.target_directory).await.unwrap();
    let path = budget.target_directory.join("report.txt");
    let offer = offer();
    for stable in [true, false] {
        budget.stable_object_identity = stable;
        let contents = if stable {
            vec![0; FILE_BYTES.len()]
        } else {
            FILE_BYTES.to_vec()
        };
        fs::write(&path, &contents).await.unwrap();
        assert!(matches!(
            DestinationWritePlanV2::create(&offer, budget.clone()).await,
            Err(DestinationPlanErrorV2::InsufficientSpace { .. })
        ));
        assert!(
            !budget
                .target_directory
                .join(".envoix-reservations-v2")
                .exists()
        );
        assert_eq!(fs::read(&path).await.unwrap(), contents);
    }
}

#[tokio::test]
async fn replay_does_not_credit_a_new_match_outside_the_accepted_plan() {
    let directory = tempdir().unwrap();
    let mut budget = request(directory.path().join("received"));
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, budget.clone())
        .await
        .unwrap();
    fs::write(budget.target_directory.join("report.txt"), FILE_BYTES)
        .await
        .unwrap();
    budget.target_allocatable_bytes = Some(POST_SAVE_RESERVE_BYTES);
    assert!(matches!(
        plan.validate_resume_request(&offer, &budget).await,
        Err(DestinationPlanErrorV2::InsufficientSpace { .. })
    ));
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
fn portable_components_keep_distinct_siblings_safe_across_platforms() {
    for (raw, expected) in [
        ("CON.txt", "_CON.txt"),
        ("aux .csv", "_aux .csv"),
        ("LPT²", "_LPT²"),
        ("report:1?.txt ", "report_1_.txt"),
        ("...", "_"),
    ] {
        assert_eq!(portable_component(raw), expected);
    }
    let reserved = format!("nul.{}xx", "界".repeat(83));
    let safe = portable_component(&reserved);
    assert!(safe.starts_with("_nul."));
    assert_eq!(safe.len(), MAX_MANIFEST_V2_COMPONENT_BYTES);

    let mut occupied = HashMap::new();
    let mut allocate = |s: &str| {
        allocate_in_memory_name(
            &portable_component(s),
            true,
            &mut occupied,
            str::to_lowercase,
        )
        .unwrap()
    };
    assert_eq!(allocate("A:B.txt"), "A_B.txt");
    assert_eq!(allocate("a_b (1).txt"), "a_b (1).txt");
    assert_eq!(allocate("a?b.TXT"), "a_b (2).TXT");
    assert_eq!(allocate("a_b.txt"), "a_b (3).txt");
    let directory =
        allocate_in_memory_name("A_B.txt", false, &mut occupied, str::to_lowercase).unwrap();
    assert_eq!(directory, "A_B.txt (1)");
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
    let plaintext = 100 * GIB;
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
        validate_space(plaintext, &budget, mode, same, retained).unwrap();
        budget.target_allocatable_bytes = Some(target + reserve - 1);
        assert!(
            matches!(validate_space(plaintext, &budget, mode, same, retained),
            Err(DestinationPlanErrorV2::InsufficientSpace { required, .. }) if required == target + reserve)
        );
        if let Some(staging) = staging {
            budget.target_allocatable_bytes = Some(target + reserve);
            budget.staging_allocatable_bytes = Some(staging + reserve - 1);
            assert!(
                matches!(validate_space(plaintext, &budget, mode, same, retained),
                Err(DestinationPlanErrorV2::InsufficientSpace { required, .. }) if required == staging + reserve)
            );
            budget.staging_allocatable_bytes = None;
            assert!(matches!(
                validate_space(plaintext, &budget, mode, same, retained),
                Err(DestinationPlanErrorV2::UnknownCapacity)
            ));
        }
    }
}

#[test]
fn resume_space_rejects_overcredit_and_checked_sum_overflow() {
    let plaintext = FILE_BYTES.len() as u64;
    let budget = request("unused".into());
    assert!(matches!(
        validate_space(
            plaintext,
            &budget,
            DestinationModeV2::DirectSave,
            false,
            plaintext + 1
        ),
        Err(DestinationPlanErrorV2::InvalidEntryState)
    ));
    for mode in [
        DestinationModeV2::DirectSave,
        DestinationModeV2::CopyAfterVerify,
    ] {
        assert!(matches!(
            validate_space(u64::MAX, &budget, mode, true, 0),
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

async fn begin_test_file(
    destination: &mut LocalDestinationProviderV2,
    manifest: &ManifestV2,
    entry_id: u32,
) -> EntryBlockV2 {
    let entry = &manifest.entries[entry_id as usize];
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
    EntryBlockV2 {
        identity,
        entry_id: entry.entry_id,
        block_index: 0,
        plaintext_offset: 0,
        plaintext_length: FILE_BYTES.len() as u32,
        encoded_bytes: FILE_BYTES.to_vec(),
    }
}

async fn write_test_file(
    destination: &mut LocalDestinationProviderV2,
    manifest: &ManifestV2,
    entry_id: u32,
) -> VerifiedEntryV2 {
    let entry = &manifest.entries[entry_id as usize];
    let digest = ContentDigestV2(*blake3::hash(FILE_BYTES).as_bytes());
    let block = begin_test_file(destination, manifest, entry_id).await;
    destination.write_block(entry, &block).await.unwrap();
    VerifiedEntryV2 {
        entry_id,
        final_digest: Some(digest),
        completion_choice: EntryCompletionChoiceV2::PayloadComplete,
    }
}

#[tokio::test]
async fn failed_background_write_does_not_credit_the_block() {
    let directory = tempdir().unwrap();
    let offer = offer();
    let plan = DestinationWritePlanV2::create(&offer, request(directory.path().join("received")))
        .await
        .unwrap();
    let mut provider = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let block = begin_test_file(&mut provider, &offer.manifest, 0).await;
    // Tokio can accept the buffer before the OS reports the failed write.
    let read_only = fs::File::open(provider.root_staging_path(0)).await.unwrap();
    provider.payloads.get_mut(&0).unwrap().file = read_only;
    let result = provider
        .write_block(&offer.manifest.entries[0], &block)
        .await;
    assert!(result.is_err());
    assert_eq!(provider.payloads[&0].bytes, 0);
    assert!(provider.block_checkpoint(0).is_none());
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
async fn finalization_rejects_replaced_reuse_path_even_when_contents_match() {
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
    assert_eq!(fs::read(&path).await.unwrap(), replacement);
    assert_eq!(fs::read(moved).await.unwrap(), FILE_BYTES);

    #[cfg(any(unix, windows))]
    {
        fs::write(&path, FILE_BYTES).await.unwrap();
        assert!(matches!(
            destination.commit_job(&offer.manifest, &[verified]).await,
            Err(ManifestV2DataError::Destination(
                DestinationPlanErrorV2::ReusedObjectLost
            ))
        ));
    }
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
        provider.rename_reserved_root(0, &source).await.unwrap();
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
async fn saved_copy_cleanup_waits_for_receipts_and_ignores_new_versions() {
    let directory = tempdir().unwrap();
    let offer = offer();
    let plan = finalization_plan(&offer, directory.path(), false).await;
    let public = plan.target_path_for_root(0).unwrap();
    let mut sink = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let verified = [stage_test_file(&mut sink, &offer.manifest, 0).await];
    let staging = sink.root_staging_path(0);
    let receipt = crate::test_support::entry_results(&offer);
    sink.results_persisted(&receipt).await;
    assert_eq!(fs::read(&staging).await.unwrap(), FILE_BYTES);
    sink.commit_job(&offer.manifest, &verified).await.unwrap();
    assert_eq!(fs::read(&staging).await.unwrap(), FILE_BYTES);
    assert!(sink.private_copies.contains_key(&0));
    let mut different_receipt = receipt.clone();
    different_receipt[0].identity.generation += 1;
    sink.results_persisted(&different_receipt).await;
    assert!(staging.exists());

    // Even byte-identical replacement files do not belong to this handle.
    fs::rename(&staging, directory.path().join("previous"))
        .await
        .unwrap();
    fs::write(&staging, FILE_BYTES).await.unwrap();
    for _ in 0..2 {
        sink.results_persisted(&receipt).await;
        assert_eq!(fs::read(&staging).await.unwrap(), FILE_BYTES);
    }
    assert_eq!(fs::read(public).await.unwrap(), FILE_BYTES);
}

#[tokio::test]
async fn saved_copy_recovery_checks_contents_and_keeps_unlisted_neighbors() {
    for changed in [false, true] {
        let directory = tempdir().unwrap();
        let offer = offer();
        let plan = finalization_plan(&offer, directory.path(), false).await;
        let public = plan.target_path_for_root(0).unwrap();
        let mut sink = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
            .await
            .unwrap();
        let verified = [stage_test_file(&mut sink, &offer.manifest, 0).await];
        let staging = sink.root_staging_path(0);
        sink.commit_job(&offer.manifest, &verified).await.unwrap();
        drop(sink);
        let unrelated = plan.staging_directory.join("unlisted.txt");
        fs::write(&unrelated, b"outside manifest").await.unwrap();
        if changed {
            fs::write(&staging, vec![0; FILE_BYTES.len()])
                .await
                .unwrap();
        }
        let mut recovered = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
            .await
            .unwrap();
        let results = crate::test_support::entry_results(&offer);
        recovered.results_persisted(&results).await;
        assert_eq!(staging.exists(), changed);
        assert_eq!(fs::read(&unrelated).await.unwrap(), b"outside manifest");
        assert_eq!(fs::read(&public).await.unwrap(), FILE_BYTES);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_copy_cleanup_leaves_a_redirected_staging_directory_untouched() {
    let directory = tempdir().unwrap();
    let offer = offer();
    let plan = finalization_plan(&offer, directory.path(), false).await;
    let mut sink = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
        .await
        .unwrap();
    let verified = [stage_test_file(&mut sink, &offer.manifest, 0).await];
    sink.commit_job(&offer.manifest, &verified).await.unwrap();
    let moved = directory.path().join("other");
    fs::rename(&plan.staging_directory, &moved).await.unwrap();
    std::os::unix::fs::symlink(&moved, &plan.staging_directory).unwrap();
    sink.results_persisted(&crate::test_support::entry_results(&offer))
        .await;
    assert!(plan.staging_directory.is_symlink());
    assert_eq!(fs::read(moved.join("root-0")).await.unwrap(), FILE_BYTES);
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

fn small_roots_offer(count: u32) -> ManifestOfferV2 {
    let mut manifest = offer().manifest;
    let root = manifest.roots.pop().unwrap();
    let entry = manifest.entries.pop().unwrap();
    for id in 0..count {
        let name = format!("file-{id}.txt");
        let mut root = root.clone();
        root.root_id = id;
        root.root_entry_id = id;
        root.requested_name.clone_from(&name);
        manifest.roots.push(root);
        manifest.entries.push(ManifestEntryV2 {
            entry_id: id,
            root_id: id,
            component: name,
            ..entry.clone()
        });
    }
    manifest.totals.file_count = count;
    manifest.totals.total_plaintext_bytes = u64::from(count) * FILE_BYTES.len() as u64;
    build_manifest_offer_v2(manifest).unwrap()
}

async fn staged_small_roots(
    directory: &Path,
    count: u32,
) -> (ManifestV2, LocalDestinationProviderV2, Vec<VerifiedEntryV2>) {
    let offer = small_roots_offer(count);
    let plan = finalization_plan(&offer, directory, true).await;
    let mut provider = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let mut verified = Vec::new();
    for id in 0..count {
        verified.push(stage_test_file(&mut provider, &offer.manifest, id).await);
    }
    (offer.manifest, provider, verified)
}

#[tokio::test]
async fn save_batch_bounds_ledger_writes_for_many_small_roots() {
    const COUNT: u32 = 128;
    let directory = tempdir().unwrap();
    let (manifest, mut provider, verified) = staged_small_roots(directory.path(), COUNT).await;
    let results = provider.commit_job(&manifest, &verified).await.unwrap();
    let writes = provider.save_ledger_writes.load(Ordering::Relaxed);
    let bytes = provider.save_ledger_bytes.load(Ordering::Relaxed);
    assert_eq!(results.len(), COUNT as usize);
    for id in 0..COUNT {
        let path = provider.plan.target_path_for_root(id).unwrap();
        assert_eq!(fs::read(path).await.unwrap(), FILE_BYTES);
    }
    let batches = u64::from(COUNT).div_ceil(MAX_SAVE_BATCH_ROOTS as u64);
    assert_eq!(writes, batches * 2);
    const MAX_BYTES_PER_ROOT: u64 = 2 * 1024;
    assert!(
        bytes < u64::from(COUNT) * MAX_BYTES_PER_ROOT,
        "wrote {bytes} bytes"
    );
}

#[tokio::test]
async fn save_batch_recovers_the_renamed_prefix_after_a_late_collision() {
    let directory = tempdir().unwrap();
    let (manifest, mut provider, verified) = staged_small_roots(directory.path(), 4).await;
    let plan = provider.plan().clone();
    let collision = plan.target_path_for_root(2).unwrap();
    fs::write(&collision, b"existing").await.unwrap();
    assert!(matches!(
        provider.commit_job(&manifest, &verified).await,
        Err(ManifestV2DataError::Destination(
            DestinationPlanErrorV2::DestinationContended
        ))
    ));
    assert_eq!(fs::read(&collision).await.unwrap(), b"existing");
    assert!(plan.target_path_for_root(0).unwrap().is_file());
    assert!(!plan.target_path_for_root(3).unwrap().exists());
    let durable: LocalSaveLedgerV2 =
        serde_json::from_slice(&fs::read(&provider.save_ledger_path).await.unwrap()).unwrap();
    assert!(
        durable
            .roots
            .iter()
            .all(|state| matches!(state, RootSaveStateV2::FinalizeIntent { .. }))
    );
    drop(provider);
    fs::remove_file(collision).await.unwrap();
    let mut recovered = LocalDestinationProviderV2::new(plan, manifest.clone())
        .await
        .unwrap();
    recovered.commit_job(&manifest, &verified).await.unwrap();
    for root in &manifest.roots {
        let path = recovered.plan.target_path_for_root(root.root_id).unwrap();
        assert_eq!(fs::read(path).await.unwrap(), FILE_BYTES);
    }
    let repeated = recovered.commit_job(&manifest, &verified).await.unwrap();
    assert_eq!(repeated.len(), manifest.roots.len());
}

#[tokio::test]
async fn save_batch_failed_intent_cannot_authorize_a_rename_on_retry() {
    for count in [1, 3] {
        let directory = tempdir().unwrap();
        let (manifest, mut provider, verified) = staged_small_roots(directory.path(), count).await;
        let blocked = provider.save_ledger_path.with_extension("tmp");
        fs::create_dir(&blocked).await.unwrap();
        for _ in 0..2 {
            assert!(provider.commit_job(&manifest, &verified).await.is_err());
            assert!(
                provider
                    .save_ledger
                    .roots
                    .iter()
                    .all(|state| matches!(state, RootSaveStateV2::Pending))
            );
            assert!(!provider.plan.target_path_for_root(0).unwrap().exists());
        }
        fs::remove_dir(blocked).await.unwrap();
        provider.commit_job(&manifest, &verified).await.unwrap();
        assert_eq!(provider.save_ledger_writes.load(Ordering::Relaxed), 2);
    }
}

#[tokio::test]
async fn save_batch_mixes_reuse_with_direct_files_and_is_idempotent() {
    let directory = tempdir().unwrap();
    let (manifest, mut provider, mut verified) = staged_small_roots(directory.path(), 3).await;
    let path = provider.plan.target_path_for_root(1).unwrap();
    fs::write(&path, FILE_BYTES).await.unwrap();
    assert!(
        provider
            .try_choose_reuse(&manifest.entries[1], verified[1].final_digest.unwrap())
            .await
            .unwrap()
    );
    verified[1].completion_choice = EntryCompletionChoiceV2::ReuseChosen;
    let results = provider.commit_job(&manifest, &verified).await.unwrap();
    assert_eq!(results[1].result, EntryResultKindV2::ReusedExisting);
    assert_eq!(results[0].result, EntryResultKindV2::Saved);
    let writes = provider.save_ledger_writes.load(Ordering::Relaxed);
    provider.commit_job(&manifest, &verified).await.unwrap();
    assert_eq!(provider.save_ledger_writes.load(Ordering::Relaxed), writes);
    assert_eq!(fs::read(path).await.unwrap(), FILE_BYTES);
}

#[tokio::test]
async fn reuse_many_standalone_files_across_batches() {
    const COUNT: u32 = 128;
    let directory = tempdir().unwrap();
    let (manifest, mut provider, mut verified) = staged_small_roots(directory.path(), COUNT).await;
    for (entry, item) in manifest.entries.iter().zip(&mut verified) {
        let path = provider.plan.target_path_for_root(entry.root_id).unwrap();
        fs::write(path, FILE_BYTES).await.unwrap();
        assert!(
            provider
                .try_choose_reuse(entry, item.final_digest.unwrap())
                .await
                .unwrap()
        );
        item.completion_choice = EntryCompletionChoiceV2::ReuseChosen;
    }
    let results = provider.commit_job(&manifest, &verified).await.unwrap();
    assert_eq!(results.len(), COUNT as usize);
    assert!(
        results
            .iter()
            .all(|item| item.result == EntryResultKindV2::ReusedExisting)
    );
}

#[tokio::test]
async fn save_batch_keeps_large_files_directories_and_explicit_copies_separate() {
    let directory = tempdir().unwrap();
    let (manifest, mut provider, _) = staged_small_roots(directory.path(), 3).await;
    let first = provider.manifest.entries[0].plaintext_size;
    provider.manifest.entries[1].plaintext_size = MAX_SAVE_BATCH_BYTES - first;
    assert_eq!(provider.save_batch_len(&manifest.roots), 2);
    provider.manifest.entries[1].plaintext_size += 1;
    assert_eq!(provider.save_batch_len(&manifest.roots), 1);
    provider.manifest.entries[1].plaintext_size = first;
    provider.manifest.entries[1].kind = ManifestEntryKindV2::Directory;
    assert_eq!(provider.save_batch_len(&manifest.roots), 1);
    assert_eq!(provider.save_batch_len(&manifest.roots[1..]), 1);
    provider.manifest.entries[1].kind = ManifestEntryKindV2::RegularFile;
    provider.plan.mode = DestinationModeV2::CopyAfterVerify;
    assert_eq!(provider.save_batch_len(&manifest.roots), 1);
}
