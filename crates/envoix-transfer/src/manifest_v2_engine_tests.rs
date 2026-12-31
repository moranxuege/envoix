use std::sync::Mutex;

use async_trait::async_trait;
use envoix_protocol::ProtocolError;
use envoix_protocol::manifest_v2::{CompressionPolicyV2, build_manifest_offer_v2};
use envoix_protocol::manifest_v2_frames::{EntryPlanV2, ProofCapabilityV2, RootPlanV2};
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::*;
use crate::test_support::{accept, offer};
use crate::{
    DestinationDecisionV2, DestinationRequestV2, DestinationWritePlanV2,
    LocalDestinationProviderV2, POST_SAVE_RESERVE_BYTES,
    delivery_v2::LEGACY_SENDER_DELIVERY_SCHEMA_VERSION,
};

struct ChannelConnection {
    reading_frame: bool,
    smart: bool,
    sent_lengths: Vec<usize>,
    digest_proposals: Vec<u32>,
    repair: bool,
    outgoing: UnboundedSender<ManifestV2Frame>,
    incoming: UnboundedReceiver<ManifestV2Frame>,
}

fn connection_pair() -> (ChannelConnection, ChannelConnection) {
    let (left_to_right, right_incoming) = unbounded_channel();
    let (right_to_left, left_incoming) = unbounded_channel();
    (
        ChannelConnection {
            reading_frame: false,
            smart: false,
            sent_lengths: Vec::new(),
            digest_proposals: Vec::new(),
            repair: false,
            outgoing: left_to_right,
            incoming: left_incoming,
        },
        ChannelConnection {
            reading_frame: false,
            smart: false,
            sent_lengths: Vec::new(),
            digest_proposals: Vec::new(),
            repair: false,
            outgoing: right_to_left,
            incoming: right_incoming,
        },
    )
}

impl ChannelConnection {
    fn queue(&self, frame: ManifestV2Frame) {
        self.outgoing.send(frame).unwrap();
    }

    fn queue_blocks(
        &self,
        start: EntryStartV2,
        bytes: &[u8],
        indices: std::ops::Range<usize>,
        complete: bool,
    ) {
        self.queue(ManifestV2Frame::EntryStart(start));
        let block = start.plaintext_block_bytes as usize;
        for index in indices {
            let chunk = &bytes[index * block..((index + 1) * block).min(bytes.len())];
            self.queue(ManifestV2Frame::EntryBlock(EntryBlockV2 {
                identity: start.identity,
                entry_id: start.entry_id,
                block_index: index as u64,
                plaintext_offset: index as u64 * u64::from(start.plaintext_block_bytes),
                plaintext_length: chunk.len() as u32,
                encoded_bytes: chunk.to_vec(),
            }));
        }
        if complete {
            self.queue(ManifestV2Frame::EntryComplete(EntryCompleteV2 {
                identity: start.identity,
                entry_id: start.entry_id,
                final_size: bytes.len() as u64,
                final_digest: ContentDigestV2(*blake3::hash(bytes).as_bytes()),
                completion_choice: EntryCompletionChoiceV2::PayloadComplete,
            }));
        }
    }

    fn cancel_job(&self, identity: JobGenerationV2) {
        use envoix_protocol::manifest_v2_frames::{CancelScopeV2, CancelV2};
        self.queue(ManifestV2Frame::Cancel(CancelV2 {
            identity,
            scope: CancelScopeV2::Job,
            entry_id: None,
            failure_code: 1,
        }));
    }
}

#[async_trait]
impl ManifestV2FrameConnection for ChannelConnection {
    fn negotiated_manifest_alpn(&self) -> Option<&[u8]> {
        use envoix_protocol::manifest_v2::{MANIFEST_V2_REPAIR_ALPN, MANIFEST_V2_SMART_ALPN};
        if self.smart {
            Some(MANIFEST_V2_SMART_ALPN)
        } else if self.repair {
            Some(MANIFEST_V2_REPAIR_ALPN)
        } else {
            None
        }
    }

    async fn send_manifest_v2_frame(
        &mut self,
        frame: ManifestV2Frame,
    ) -> Result<(), ProtocolError> {
        if let ManifestV2Frame::EntryBlock(ref block) = frame {
            self.sent_lengths.push(block.encoded_bytes.len());
        }
        if let ManifestV2Frame::EntryContentDigest(ref digest) = frame
            && digest.decision == EntryDigestDecisionV2::Proposed
        {
            self.digest_proposals.push(digest.entry_id);
        }
        self.outgoing.send(frame).expect("peer remains open");
        Ok(())
    }

    async fn recv_manifest_v2_frame(&mut self) -> Result<ManifestV2Frame, ProtocolError> {
        assert!(!self.reading_frame, "a partially read frame was abandoned");
        self.reading_frame = true;
        let frame = self.incoming.recv().await.expect("peer frame");
        self.reading_frame = false;
        Ok(frame)
    }

    fn export_keying_material(
        &self,
        _label: &[u8],
        _context: &[u8],
    ) -> Result<[u8; 32], ProtocolError> {
        Ok([0x91; 32])
    }

    async fn close(&mut self) -> Result<(), ProtocolError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingProgress {
    phases: Mutex<Vec<ManifestV2ProgressPhase>>,
    payload: tokio::sync::watch::Sender<u64>,
}

impl ManifestV2ProgressSink for RecordingProgress {
    fn on_progress(&self, completed_plaintext_bytes: u64, _total_plaintext_bytes: u64) {
        self.payload.send_replace(completed_plaintext_bytes);
    }

    fn on_phase(&self, phase: ManifestV2ProgressPhase) {
        self.phases.lock().unwrap().push(phase);
    }
}

#[test]
fn smart_initial_hint_uses_only_the_case_insensitive_final_extension() {
    for component in [
        "report.txt",
        "REPORT.JSON",
        "report.backup.JsOn",
        ".config.YAML",
    ] {
        assert_eq!(
            encoding_for_component(component, CompressionPolicyV2::Smart),
            EntryEncodingV2::Zstd,
            "{component}"
        );
    }

    for component in [
        ".env",
        "README",
        "unknown.bin",
        "archive.zip",
        "archive.tar.gz",
        "photo.JPG",
        "report.txt.zst",
    ] {
        assert_eq!(
            encoding_for_component(component, CompressionPolicyV2::Smart),
            EntryEncodingV2::Identity,
            "{component}"
        );
    }
}

#[test]
fn explicit_compression_policies_ignore_the_extension() {
    assert_eq!(
        encoding_for_component("archive.zip", CompressionPolicyV2::Always),
        EntryEncodingV2::Zstd
    );
    assert_eq!(
        encoding_for_component("report.txt", CompressionPolicyV2::Never),
        EntryEncodingV2::Identity
    );
}

fn encoding_for_component(component: &str, policy: CompressionPolicyV2) -> EntryEncodingV2 {
    let mut entry = offer().manifest.entries[0].clone();
    entry.component = component.into();
    select_entry_encoding(&entry, policy)
}

#[tokio::test]
async fn schema_two_transfer_migration_replays_the_legacy_smart_heuristic_once() {
    let temporary = tempdir().unwrap();
    let text_path = temporary.path().join("random.txt");
    let binary_path = temporary.path().join("repetitive.bin");
    let mut random_text = Vec::with_capacity(LEGACY_SMART_COMPRESSION_SAMPLE_BYTES);
    for counter in 0_u32..2048 {
        random_text.extend_from_slice(blake3::hash(&counter.to_le_bytes()).as_bytes());
    }
    fs::write(&text_path, random_text).await.unwrap();
    fs::write(
        &binary_path,
        vec![b'x'; LEGACY_SMART_COMPRESSION_SAMPLE_BYTES],
    )
    .await
    .unwrap();

    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    job.add_local_path(text_path).await.unwrap();
    job.add_local_path(binary_path).await.unwrap();
    job.prepare_all().await.unwrap();
    let offer = build_manifest_offer_v2(job.seal_for_send().unwrap().clone()).unwrap();
    let accept = accept_all_entries(&offer);
    let accept_digest =
        canonical_manifest_v2_frame_body_digest(&ManifestV2Frame::Accept(accept.clone())).unwrap();
    let mut record = SenderDeliveryRecordV2::new(&offer);

    let text_entry = offer
        .manifest
        .entries
        .iter()
        .find(|entry| entry.component == "random.txt")
        .unwrap();
    let binary_entry = offer
        .manifest
        .entries
        .iter()
        .find(|entry| entry.component == "repetitive.bin")
        .unwrap();
    assert_eq!(
        record.frozen_entry_encoding(text_entry.entry_id).unwrap(),
        EntryEncodingV2::Zstd
    );
    assert_eq!(
        record.frozen_entry_encoding(binary_entry.entry_id).unwrap(),
        EntryEncodingV2::Identity
    );
    record.commit_accept(&accept, accept_digest).unwrap();

    let mut legacy = serde_json::to_value(record).unwrap();
    legacy["schema_version"] = json!(LEGACY_SENDER_DELIVERY_SCHEMA_VERSION);
    legacy.as_object_mut().unwrap().remove("entry_encodings");
    let mut legacy: SenderDeliveryRecordV2 = serde_json::from_value(legacy).unwrap();
    prepare_sender_entry_encodings(&job, &mut legacy, &offer)
        .await
        .unwrap();

    assert_eq!(
        legacy.frozen_entry_encoding(text_entry.entry_id).unwrap(),
        EntryEncodingV2::Identity
    );
    assert_eq!(
        legacy.frozen_entry_encoding(binary_entry.entry_id).unwrap(),
        EntryEncodingV2::Zstd
    );

    let store = SenderDeliveryStoreV2::new(temporary.path().join("sender-state"));
    store.save(&legacy).await.unwrap();
    let restored = store.load(legacy.identity()).await.unwrap().unwrap();
    assert_eq!(
        restored.frozen_entry_encoding(text_entry.entry_id).unwrap(),
        EntryEncodingV2::Identity
    );
    assert_eq!(
        restored
            .frozen_entry_encoding(binary_entry.entry_id)
            .unwrap(),
        EntryEncodingV2::Zstd
    );
}

#[tokio::test]
async fn entry_start_and_resumed_send_use_the_same_frozen_encoding() {
    let temporary = tempdir().unwrap();
    let source_path = temporary.path().join("payload.txt");
    fs::write(
        &source_path,
        vec![b'x'; DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize * 2 + 7],
    )
    .await
    .unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    job.add_local_path(source_path).await.unwrap();
    job.prepare_all().await.unwrap();
    let item_id = job.list_roots()[0].item_id;
    job.hash_entry(item_id).await.unwrap();
    let offer = build_manifest_offer_v2(job.seal_for_send().unwrap().clone()).unwrap();
    let entry = &offer.manifest.entries[0];
    let record = SenderDeliveryRecordV2::new(&offer);
    let frozen = record.frozen_entry_encoding(entry.entry_id).unwrap();
    assert_eq!(frozen, EntryEncodingV2::Zstd);

    let checkpoint = temporary.path().join("prefix.b3");
    let mut first_connection = CapturingConnection::default();
    let mut first_completed = 0;
    send_file(
        &mut first_connection,
        record.identity(),
        entry,
        EntryPlanV2 {
            entry_id: entry.entry_id,
            disposition: EntryDispositionV2::ReceivePayload,
            next_plaintext_block: 0,
        },
        job.source_for_sealed_entry(entry.entry_id).unwrap(),
        frozen,
        FileTransferProgress {
            possible_reuse: false,
            smart: None,
            repair: None,
            prefix_cache: Some((&checkpoint, offer.structural_digest)),
            completed_plaintext_bytes: &mut first_completed,
            total_plaintext_bytes: entry.plaintext_size,
            sink: &RecordingProgress::default(),
            resumed_entry_bytes: 0,
        },
    )
    .await
    .unwrap();

    let store = crate::TransferJobStore::new(temporary.path().join("jobs"));
    store.save(&job).await.unwrap();
    let reopened = store.load(job.job_id()).await.unwrap().unwrap();
    let source = reopened.source_for_sealed_entry(entry.entry_id).unwrap();
    let bytes_read = source.bytes_read.clone();
    let mut resumed_connection = CapturingConnection::default();
    let mut resumed_completed = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64;
    send_file(
        &mut resumed_connection,
        record.identity(),
        entry,
        EntryPlanV2 {
            entry_id: entry.entry_id,
            disposition: EntryDispositionV2::ReceivePayload,
            next_plaintext_block: 1,
        },
        source,
        frozen,
        FileTransferProgress {
            possible_reuse: false,
            smart: Some(&mut SmartCompression::new().unwrap()),
            repair: None,
            prefix_cache: Some((&checkpoint, offer.structural_digest)),
            completed_plaintext_bytes: &mut resumed_completed,
            total_plaintext_bytes: entry.plaintext_size,
            sink: &RecordingProgress::default(),
            resumed_entry_bytes: DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        bytes_read.load(std::sync::atomic::Ordering::Relaxed),
        entry.plaintext_size - u64::from(DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES)
    );
    assert_eq!(resumed_completed, entry.plaintext_size);
    assert_eq!(entry_start_encoding(&first_connection.sent), Some(frozen));
    assert_eq!(entry_start_encoding(&resumed_connection.sent), Some(frozen));
    // Changing profiles on reconnect must not change the stored start frame.
    let tail_len = |connection: &CapturingConnection| {
        connection.sent.iter().find_map(|frame| match frame {
            ManifestV2Frame::EntryBlock(block) if block.block_index == 2 => {
                Some(block.encoded_bytes.len())
            }
            _ => None,
        })
    };
    assert!(tail_len(&first_connection).unwrap() > 7);
    assert_eq!(tail_len(&resumed_connection), Some(7));
    assert!(resumed_connection.sent.iter().any(|frame| matches!(
        frame,
        ManifestV2Frame::EntryBlock(block) if block.block_index == 1
    )));
    assert!(!resumed_connection.sent.iter().any(|frame| matches!(
        frame,
        ManifestV2Frame::EntryBlock(block) if block.block_index == 0
    )));
}

fn accept_all_entries(offer: &ManifestOfferV2) -> ManifestAcceptV2 {
    ManifestAcceptV2 {
        identity: JobGenerationV2 {
            job_id: offer.manifest.job_id,
            generation: offer.manifest.generation,
        },
        manifest_digest: offer.structural_digest,
        accept_nonce: [0x31; 32],
        proof_capability: ProofCapabilityV2([0x41; 32]),
        plan_revision: 1,
        root_plans: offer
            .manifest
            .roots
            .iter()
            .map(|root| RootPlanV2 {
                root_id: root.root_id,
                planned_name: root.requested_name.clone(),
            })
            .collect(),
        entry_plans: offer
            .manifest
            .entries
            .iter()
            .map(|entry| EntryPlanV2 {
                entry_id: entry.entry_id,
                disposition: EntryDispositionV2::ReceivePayload,
                next_plaintext_block: 0,
            })
            .collect(),
    }
}

#[derive(Default)]
struct CapturingConnection {
    reuse: bool,
    sent: Vec<ManifestV2Frame>,
}

#[async_trait]
impl ManifestV2FrameConnection for CapturingConnection {
    async fn send_manifest_v2_frame(
        &mut self,
        frame: ManifestV2Frame,
    ) -> Result<(), ProtocolError> {
        self.sent.push(frame);
        Ok(())
    }

    async fn recv_manifest_v2_frame(&mut self) -> Result<ManifestV2Frame, ProtocolError> {
        let Some(ManifestV2Frame::EntryContentDigest(proposal)) = self.sent.last() else {
            panic!("expected a deferred digest proposal");
        };
        assert_eq!(proposal.decision, EntryDigestDecisionV2::Proposed);
        Ok(ManifestV2Frame::EntryContentDigest(
            EntryContentDigestFrameV2 {
                decision: if self.reuse {
                    EntryDigestDecisionV2::ReuseExisting
                } else {
                    EntryDigestDecisionV2::ContinuePayload
                },
                ..*proposal
            },
        ))
    }

    fn export_keying_material(
        &self,
        _label: &[u8],
        _context: &[u8],
    ) -> Result<[u8; 32], ProtocolError> {
        Ok([0x91; 32])
    }

    async fn close(&mut self) -> Result<(), ProtocolError> {
        Ok(())
    }
}

fn entry_start_encoding(frames: &[ManifestV2Frame]) -> Option<EntryEncodingV2> {
    frames.iter().find_map(|frame| match frame {
        ManifestV2Frame::EntryStart(start) => Some(start.encoding),
        _ => None,
    })
}

#[tokio::test]
async fn receiver_ledger_round_trips_and_authenticates_resume_identity() {
    let offer = offer();
    let accept = accept(&offer);
    let ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept.clone()).unwrap();
    assert!(!ledger.requires_authenticated_resume());
    ledger.validate(&offer.manifest).unwrap();

    let temporary = tempdir().unwrap();
    let store = ReceiverDataPlaneStoreV2::new(temporary.path());
    store.save(&ledger).await.unwrap();
    let restored = store.load(accept.identity).await.unwrap().unwrap();
    assert_eq!(restored.resume_status(), ledger.resume_status());

    let valid = ResumeRequestV2 {
        identity: accept.identity,
        offer: offer.clone(),
        accept_body_digest: ledger.accept_body_digest(),
        sender_checkpoint_digest: sender_checkpoint_digest(
            offer.structural_digest,
            ledger.accept_body_digest(),
            SenderResumeIntentV2::ContinueData,
        ),
        challenge_nonce: [0xa1; 32],
    };
    restored.validate_resume_request(&valid).unwrap();
    assert_eq!(
        sender_resume_intent(offer.structural_digest, ledger.accept_body_digest(), &valid).unwrap(),
        SenderResumeIntentV2::ContinueData
    );
    let mut wrong = valid;
    wrong.accept_body_digest = ContentDigestV2([0xa2; 32]);
    assert!(matches!(
        restored.validate_resume_request(&wrong),
        Err(ManifestV2DataError::AcceptMismatch)
    ));
}

#[test]
fn ledger_rejects_tampered_accept_and_invalid_sender_checkpoint() {
    let offer = offer();
    let accept = accept(&offer);
    let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept.clone()).unwrap();
    ledger.accept.plan_revision += 1;
    assert!(matches!(
        ledger.validate(&offer.manifest),
        Err(ManifestV2DataError::InvalidLedger(_))
    ));

    let request = ResumeRequestV2 {
        identity: accept.identity,
        offer: offer.clone(),
        accept_body_digest: ContentDigestV2([0xa3; 32]),
        sender_checkpoint_digest: ContentDigestV2([0xa4; 32]),
        challenge_nonce: [0xa5; 32],
    };
    assert!(matches!(
        sender_resume_intent(
            offer.structural_digest,
            request.accept_body_digest,
            &request
        ),
        Err(ManifestV2DataError::InvalidLedger(_))
    ));
}

#[test]
fn block_validation_rejects_offsets_and_partial_nonterminal_blocks() {
    let offer = offer();
    let accept = accept(&offer);
    let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept.clone()).unwrap();
    ledger.entries[0].start = Some(EntryStartV2 {
        identity: accept.identity,
        entry_id: 0,
        encoding: EntryEncodingV2::Identity,
        plaintext_block_bytes: 4,
    });
    let entry = &offer.manifest.entries[0];
    let wrong_offset = EntryBlockV2 {
        identity: accept.identity,
        entry_id: 0,
        block_index: 0,
        plaintext_offset: 1,
        plaintext_length: 4,
        encoded_bytes: vec![0; 4],
    };
    assert!(matches!(
        validate_block(entry, &ledger.entries[0], &wrong_offset, false),
        Err(ManifestV2DataError::BlockOrder)
    ));
    let mut block = EntryBlockV2 {
        plaintext_offset: 0,
        ..wrong_offset
    };
    let valid =
        |block: &EntryBlockV2, smart| validate_block(entry, &ledger.entries[0], block, smart);
    assert_eq!(valid(&block, true).unwrap(), EntryEncodingV2::Identity);
    block.encoded_bytes.push(1);
    assert!(valid(&block, true).is_err());
    block.encoded_bytes.truncate(3);
    assert!(valid(&block, false).is_err());
    assert_eq!(valid(&block, true).unwrap(), EntryEncodingV2::Zstd);
    assert!(decode_block(EntryEncodingV2::Zstd, block.clone()).is_err());
    block.plaintext_length = 3;
    assert!(valid(&block, true).is_err());
}

#[tokio::test]
async fn compressed_data_plane_saves_before_returning_results() {
    let bytes = vec![b'x'; 128 * 1024];
    let lengths =
        transfer_and_measure("report.txt", &bytes, CompressionPolicyV2::Always, false).await;
    assert!(lengths[0] < bytes.len());
}

#[tokio::test]
async fn smart_blocks_mix_storage_modes_without_changing_the_plaintext_digest() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let mut bytes = vec![b'y'; 2 * block + 43];
    blake3::Hasher::new()
        .finalize_xof()
        .fill(&mut bytes[block..2 * block]);
    let lengths = transfer_and_measure("mixed.bin", &bytes, CompressionPolicyV2::Smart, true).await;
    assert_eq!(lengths.len(), 3);
    assert!(
        lengths[0] < block / 4,
        "initial binary hint should yield to actual data"
    );
    assert_eq!(&lengths[1..], &[block, 43]);
}

#[tokio::test]
async fn explicit_modes_and_legacy_smart_keep_their_wire_encoding() {
    let bytes = vec![b'z'; 128 * 1024];
    for (name, policy, smart, compressed) in [
        ("backup.bin", CompressionPolicyV2::Smart, false, false),
        ("report.txt", CompressionPolicyV2::Smart, false, true),
        ("backup.bin", CompressionPolicyV2::Always, true, true),
        ("report.txt", CompressionPolicyV2::Never, true, false),
    ] {
        let lengths = transfer_and_measure(name, &bytes, policy, smart).await;
        assert_eq!(lengths.len(), 1);
        assert_eq!(lengths[0] < bytes.len(), compressed);
    }
    let tiny = b"hello";
    let forced = transfer_and_measure("tiny.bin", tiny, CompressionPolicyV2::Always, true).await;
    assert!(forced[0] > tiny.len());
    let smart = transfer_and_measure("tiny.txt", tiny, CompressionPolicyV2::Smart, true).await;
    assert_eq!(smart, [tiny.len()]);
}

async fn transfer_and_measure(
    name: &str,
    source_bytes: &[u8],
    policy: CompressionPolicyV2,
    smart: bool,
) -> Vec<usize> {
    let temporary = tempdir().unwrap();
    let source = temporary.path().join(name);
    fs::write(&source, source_bytes).await.unwrap();
    let mut job = CanonicalTransferJob::new(policy).unwrap();
    job.add_local_path(source).await.unwrap();
    job.prepare_all().await.unwrap();
    if !smart {
        let file_id = job.list_roots()[0].item_id;
        job.hash_entry(file_id).await.unwrap();
    }
    let (sent, _) = transfer_prepared_job(temporary.path(), job, smart).await;
    assert_eq!(
        fs::read(temporary.path().join("received").join(name))
            .await
            .unwrap(),
        source_bytes
    );
    sent.sent_lengths
}

#[test]
fn chosen_reuse_counts_as_progress_but_never_as_retained_staging() {
    let offer = offer();
    let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept(&offer)).unwrap();
    ledger.entries[0].arbiter = EntryArbiterV2::ReuseChosen;
    assert_eq!(ledger.staged_payload_bytes(&offer.manifest).unwrap(), 0);
    assert_eq!(
        ledger.local_progress(&offer.manifest).unwrap(),
        offer.manifest.totals.total_plaintext_bytes
    );
    assert_eq!(ledger.pending_reuse_entries().count(), 1);
}

#[tokio::test]
async fn deferred_folder_entries_complete_without_round_trips_and_root_reuse_still_works() {
    let temporary = tempdir().unwrap();
    let base = temporary.path();
    let folder = base.join("folder");
    let target = base.join("received");
    fs::create_dir_all(folder.join("sub")).await.unwrap();
    fs::create_dir(&target).await.unwrap();
    let nested = [("note", "one"), ("sub/note", "two"), ("sub/empty", "")];
    for (name, bytes) in nested {
        fs::write(folder.join(name), bytes).await.unwrap();
    }
    let existing = base.join("existing.txt");
    fs::write(&existing, b"same content").await.unwrap();
    fs::copy(&existing, target.join("existing.txt"))
        .await
        .unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    job.add_local_path(folder).await.unwrap();
    job.add_local_path(existing).await.unwrap();
    job.prepare_all().await.unwrap();
    let (sent, results) = transfer_prepared_job(base, job, false).await;
    let existing = results.last().unwrap();
    assert_eq!(sent.digest_proposals, [existing.entry_id]);
    assert_eq!(sent.sent_lengths.len(), 2);
    assert_eq!(existing.result, EntryResultKindV2::ReusedExisting);
    assert_eq!(
        fs::read(target.join("existing.txt")).await.unwrap(),
        b"same content"
    );
    for (name, bytes) in nested {
        assert_eq!(
            fs::read(target.join("folder").join(name)).await.unwrap(),
            bytes.as_bytes()
        );
    }
}

#[tokio::test]
async fn deferred_standalone_files_only_wait_for_possible_name_collisions() {
    const NEW_FILES: u32 = 32;
    let temporary = tempdir().unwrap();
    let base = temporary.path();
    let target = base.join("received");
    fs::create_dir(&target).await.unwrap();
    fs::write(target.join("occupied.txt"), b"old")
        .await
        .unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
    for id in 0..NEW_FILES {
        let path = base.join(format!("{id}.txt"));
        fs::write(&path, id.to_le_bytes()).await.unwrap();
        job.add_local_path(path).await.unwrap();
    }
    let occupied = base.join("occupied.txt");
    fs::write(&occupied, b"new").await.unwrap();
    job.add_local_path(occupied).await.unwrap();
    job.prepare_all().await.unwrap();
    let (sent, results) = transfer_prepared_job(base, job, true).await;
    assert_eq!(sent.digest_proposals, [NEW_FILES]);
    assert_eq!(results.len(), NEW_FILES as usize + 1);
    assert!(results.iter().all(|r| r.result == EntryResultKindV2::Saved));
    assert_eq!(fs::read(target.join("occupied.txt")).await.unwrap(), b"old");
    assert_eq!(
        fs::read(target.join("occupied (1).txt")).await.unwrap(),
        b"new"
    );
    for id in 0..NEW_FILES {
        assert_eq!(
            fs::read(target.join(format!("{id}.txt"))).await.unwrap(),
            id.to_le_bytes()
        );
    }
}

fn target_request(base: &Path) -> DestinationRequestV2 {
    DestinationRequestV2 {
        target_directory: base.join("received"),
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
async fn adjacent_files_share_a_sync_only_for_a_ready_valid_start() {
    use crate::test_support::FILE_BYTES;

    struct AtCredit<F>(F);
    impl<F: Fn() + Send + Sync> ManifestV2ProgressSink for AtCredit<F> {
        fn on_progress(&self, bytes: u64, _: u64) {
            if bytes > 0 {
                assert_eq!(bytes, FILE_BYTES.len() as u64);
                (self.0)();
            }
        }
        fn on_phase(&self, _: ManifestV2ProgressPhase) {}
    }

    // The next start is buffered, late, or repeats the wrong entry.
    for buffered in [Some(1), None, Some(0)] {
        let temp = tempdir().unwrap();
        let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
        for name in ["a", "b"] {
            let path = temp.path().join(name);
            fs::write(&path, FILE_BYTES).await.unwrap();
            job.add_local_path(path).await.unwrap();
        }
        job.prepare_all().await.unwrap();
        let offer = build_manifest_offer_v2(job.seal_for_send().unwrap().clone()).unwrap();
        let plan = DestinationWritePlanV2::create(&offer, target_request(temp.path()))
            .await
            .unwrap();
        let accept = plan.create_initial_accept(&offer).unwrap();
        let identity = accept.identity;
        let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept).unwrap();
        let mut sink = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
            .await
            .unwrap();
        let store = ReceiverDataPlaneStoreV2::new(temp.path().join("receiver-state"));
        let path = store.ledger_path(identity);
        let (sender, mut receiver) = connection_pair();
        let first = EntryStartV2 {
            identity,
            entry_id: 0,
            encoding: EntryEncodingV2::Identity,
            plaintext_block_bytes: DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
        };
        sender.queue_blocks(first, FILE_BYTES, 0..1, true);
        let start = |entry_id| {
            sender.queue(ManifestV2Frame::EntryStart(EntryStartV2 {
                entry_id,
                ..first
            }))
        };
        if let Some(id) = buffered {
            start(id);
        }
        let progress = AtCredit(|| {
            // At the first byte credit the next start must already be present
            // if it was ready. A late peer waits for credit before sending it.
            let journal = std::fs::read_to_string(&path).unwrap();
            let last: ReceiverEntryCheckpointV2 =
                serde_json::from_str(journal.lines().last().unwrap()).unwrap();
            assert_eq!(last.entry_id, u32::from(buffered == Some(1)));
            if buffered.is_none() {
                start(1);
            }
            sender.cancel_job(identity);
        });
        let receive = ManifestV2DataPlane::receive(
            &offer,
            &mut ledger,
            &store,
            &mut sink,
            &mut receiver,
            &progress,
            &NoopManifestV2ResultGate,
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), receive)
            .await
            .expect("a delayed EntryStart must not hold back the previous file");
        assert!(matches!(
            result,
            Err(ManifestV2DataError::UnexpectedFrame(_))
        ));
        let restored = store.load(identity).await.unwrap().unwrap();
        restored.validate(&offer.manifest).unwrap();
        assert!(restored.entries[0].completion.is_some());
        assert_eq!(restored.entries[1].start.is_some(), buffered != Some(0));
        assert_eq!(restored.entries[1].plaintext_bytes, 0);
        if buffered == Some(1) {
            // Simulate a crash between the two newline-delimited records.
            let mut bytes = fs::read(&path).await.unwrap();
            assert_eq!(bytes.pop(), Some(b'\n'));
            fs::write(&path, bytes).await.unwrap();
            let torn = store.load(identity).await.unwrap().unwrap();
            torn.validate(&offer.manifest).unwrap();
            assert_eq!(torn.entries[0], restored.entries[0]);
            assert!(torn.entries[1].start.is_none());
        }
    }
}

async fn transfer_prepared_job(
    base: &Path,
    job: CanonicalTransferJob,
    smart: bool,
) -> (ChannelConnection, Vec<EntryResultV2>) {
    transfer_to_destination(base, job, smart, target_request(base)).await
}

#[tokio::test]
async fn failed_result_snapshot_preserves_staging_and_retries_without_payload() {
    use crate::test_support::FILE_BYTES;

    struct BlockSnapshot(PathBuf);
    #[async_trait]
    impl ManifestV2ResultGate for BlockSnapshot {
        async fn commit_results(
            &self,
            _: &ManifestV2,
            _: &mut [SavedEntryV2],
        ) -> Result<(), ManifestV2DataError> {
            // Only the final snapshot should fail, after the file was published.
            fs::create_dir(&self.0).await?;
            Ok(())
        }
    }

    let temp = tempdir().unwrap();
    let base = temp.path();
    let offer = offer();
    let mut request = target_request(base);
    let target = request.target_directory.join("report.txt");
    let private = base.join("private");
    request.copy_staging_directory = Some(private.clone());
    request.decision = DestinationDecisionV2::ContinueWithCopyAfterVerify;
    request.staging_allocatable_bytes = request.target_allocatable_bytes;
    let plan = DestinationWritePlanV2::create(&offer, request)
        .await
        .unwrap();
    let accept = plan.create_initial_accept(&offer).unwrap();
    let identity = accept.identity;
    let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept).unwrap();
    let mut sink = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let store = ReceiverDataPlaneStoreV2::new(base.join("receiver-state"));
    let blocker = BlockSnapshot(store.ledger_path(identity).with_extension("tmp"));
    let (sender, mut receiver) = connection_pair();
    let progress = RecordingProgress::default();
    sender.queue_blocks(
        EntryStartV2 {
            identity,
            entry_id: 0,
            encoding: EntryEncodingV2::Identity,
            plaintext_block_bytes: DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
        },
        FILE_BYTES,
        0..1,
        true,
    );
    let mut hasher = blake3::Hasher::new();
    update_completion_set(
        &mut hasher,
        EntryCompleteV2 {
            identity,
            entry_id: 0,
            final_size: FILE_BYTES.len() as u64,
            final_digest: ContentDigestV2(*blake3::hash(FILE_BYTES).as_bytes()),
            completion_choice: EntryCompletionChoiceV2::PayloadComplete,
        },
    )
    .unwrap();
    let finish = ManifestV2Frame::JobComplete(JobCompleteV2 {
        identity,
        sender_completion_set_digest: ContentDigestV2(*hasher.finalize().as_bytes()),
    });
    sender.queue(finish.clone());
    let failed = ManifestV2DataPlane::receive(
        &offer,
        &mut ledger,
        &store,
        &mut sink,
        &mut receiver,
        &progress,
        &blocker,
    )
    .await;
    assert!(
        matches!(failed, Err(ManifestV2DataError::Io(_))),
        "{failed:?}"
    );
    assert!(blocker.0.is_dir());
    let mut jobs = fs::read_dir(private.join("envoix-staging-v2"))
        .await
        .unwrap();
    let staged = jobs.next_entry().await.unwrap().unwrap().path();
    drop(jobs);
    assert_eq!(fs::read(staged.join("root-0")).await.unwrap(), FILE_BYTES);
    assert_eq!(fs::read(&target).await.unwrap(), FILE_BYTES);
    let durable = store.load(identity).await.unwrap().unwrap();
    assert!(durable.completed_summary().is_none());
    assert!(ledger.completed_summary().is_none());
    assert_eq!(ledger.entries, durable.entries);

    fs::remove_dir(blocker.0).await.unwrap();
    sender.queue(finish);
    drop(sender.outgoing);
    let saved = ManifestV2DataPlane::receive(
        &offer,
        &mut ledger,
        &store,
        &mut sink,
        &mut receiver,
        &progress,
        &NoopManifestV2ResultGate,
    )
    .await
    .unwrap();
    assert_eq!(
        saved.entry_results,
        crate::test_support::entry_results(&offer)
    );
    assert!(
        store
            .load(identity)
            .await
            .unwrap()
            .unwrap()
            .has_committed_results()
    );
    assert_eq!(fs::read(&target).await.unwrap(), FILE_BYTES);
    assert!(!staged.exists());
}

#[tokio::test]
async fn persisted_results_retire_private_staging_in_both_save_modes() {
    for copy in [true, false] {
        let temp = tempdir().unwrap();
        let base = temp.path();
        let folder = base.join("album");
        fs::create_dir_all(folder.join("sub/empty")).await.unwrap();
        fs::write(folder.join("sub/photo"), b"inner").await.unwrap();
        let file = base.join("outside.txt");
        fs::write(&file, b"outer").await.unwrap();
        let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
        job.add_local_path(folder.clone()).await.unwrap();
        job.add_local_path(file.clone()).await.unwrap();
        job.prepare_all().await.unwrap();
        let mut request = target_request(base);
        let target = request.target_directory.clone();
        let private = base.join("private");
        if copy {
            request.copy_staging_directory = Some(private.clone());
            request.decision = DestinationDecisionV2::ContinueWithCopyAfterVerify;
            request.staging_allocatable_bytes = request.target_allocatable_bytes;
        }
        let (_, results) = transfer_to_destination(base, job, false, request).await;
        let store = ReceiverDataPlaneStoreV2::new(base.join("receiver-state"));
        let saved = store
            .load(results[0].identity)
            .await
            .unwrap()
            .unwrap()
            .completed_summary()
            .unwrap();
        assert_eq!(saved.entry_results, results);
        assert_eq!(
            fs::read(target.join("album/sub/photo")).await.unwrap(),
            b"inner"
        );
        assert!(target.join("album/sub/empty").is_dir());
        assert_eq!(
            fs::read(target.join("outside.txt")).await.unwrap(),
            b"outer"
        );
        assert_eq!(fs::read(folder.join("sub/photo")).await.unwrap(), b"inner");
        assert_eq!(fs::read(file).await.unwrap(), b"outer");
        for staging in [
            private.join("envoix-staging-v2"),
            target.join(".envoix-staging-v2"),
        ] {
            if staging.exists() {
                let mut entries = fs::read_dir(staging).await.unwrap();
                assert!(
                    entries.next_entry().await.unwrap().is_none(),
                    "saved job left a private staging tree (copy={copy})"
                );
            }
        }
    }
}

async fn transfer_to_destination(
    base: &Path,
    mut job: CanonicalTransferJob,
    smart: bool,
    request: DestinationRequestV2,
) -> (ChannelConnection, Vec<EntryResultV2>) {
    let manifest = job.seal_for_send().unwrap().clone();
    let offer = build_manifest_offer_v2(manifest).unwrap();

    let plan = DestinationWritePlanV2::create(&offer, request)
        .await
        .unwrap();
    let accept = plan.create_initial_accept(&offer).unwrap();
    let mut destination = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    let mut receiver_ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept.clone()).unwrap();
    let receiver_store = ReceiverDataPlaneStoreV2::new(base.join("receiver-state"));
    let sender_store = SenderDeliveryStoreV2::new(base.join("sender-state"));
    let mut sender_record = SenderDeliveryRecordV2::new(&offer);
    let sender_progress = RecordingProgress::default();
    let receiver_progress = RecordingProgress::default();
    let (mut sender_connection, mut receiver_connection) = connection_pair();
    sender_connection.smart = smart;
    receiver_connection.smart = smart;

    let sender = ManifestV2DataPlane::send(
        &job,
        &mut sender_record,
        &sender_store,
        &mut sender_connection,
        &sender_progress,
    );
    let receiver = async {
        assert_eq!(
            receiver_connection.recv_manifest_v2_frame().await.unwrap(),
            ManifestV2Frame::Offer(offer.clone())
        );
        receiver_connection
            .send_manifest_v2_frame(ManifestV2Frame::Accept(accept))
            .await
            .unwrap();
        ManifestV2DataPlane::receive(
            &offer,
            &mut receiver_ledger,
            &receiver_store,
            &mut destination,
            &mut receiver_connection,
            &receiver_progress,
            &NoopManifestV2ResultGate,
        )
        .await
    };
    let (sender_result, receiver_result) = tokio::join!(sender, receiver);
    let sender_result = sender_result.unwrap();
    let receiver_result = receiver_result.unwrap();

    assert_eq!(sender_result.entry_results, receiver_result.entry_results);
    assert_eq!(
        sender_record.phase(),
        SenderTransferPhaseV2::WaitingForReceiverSave
    );
    assert_eq!(
        *receiver_progress.phases.lock().unwrap(),
        [
            ManifestV2ProgressPhase::Transferring,
            ManifestV2ProgressPhase::Verifying,
            ManifestV2ProgressPhase::Saving,
            ManifestV2ProgressPhase::FinalizingDelivery,
        ]
    );
    (sender_connection, sender_result.entry_results)
}

#[test]
fn sender_rejects_a_result_digest_that_differs_from_entry_complete() {
    let offer = offer();
    let identity = JobGenerationV2 {
        job_id: offer.manifest.job_id,
        generation: offer.manifest.generation,
    };
    let entry = &offer.manifest.entries[0];
    let completion = EntryCompleteV2 {
        identity,
        entry_id: entry.entry_id,
        final_size: entry.plaintext_size,
        final_digest: ContentDigestV2([0x11; 32]),
        completion_choice: EntryCompletionChoiceV2::PayloadComplete,
    };
    let result = EntryResultV2 {
        identity,
        entry_id: entry.entry_id,
        result: EntryResultKindV2::Saved,
        final_size: entry.plaintext_size,
        final_digest: Some(ContentDigestV2([0x22; 32])),
        final_component_override: None,
    };

    assert!(matches!(
        validate_entry_result(entry, identity, completion, &result),
        Err(ManifestV2DataError::FinalMismatch)
    ));
}

#[tokio::test]
async fn resume_discards_first_block_synced_before_checkpoint() {
    check_first_block_restart(false).await;
}

#[tokio::test]
async fn resume_preserves_parent_directory_after_first_block_crash() {
    check_first_block_restart(true).await;
}

async fn check_first_block_restart(in_directory: bool) {
    use crate::test_support::FILE_BYTES;

    let temporary = tempdir().unwrap();
    let offer = if in_directory {
        let folder = temporary.path().join("folder");
        fs::create_dir(&folder).await.unwrap();
        fs::write(folder.join("report.txt"), FILE_BYTES)
            .await
            .unwrap();
        let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Never).unwrap();
        job.add_local_path(folder).await.unwrap();
        job.prepare_all().await.unwrap();
        build_manifest_offer_v2(job.seal_for_send().unwrap().clone()).unwrap()
    } else {
        offer()
    };
    let plan = DestinationWritePlanV2::create(
        &offer,
        DestinationRequestV2 {
            target_directory: temporary.path().join("received"),
            copy_staging_directory: None,
            decision: DestinationDecisionV2::UseDirectSave,
            target_allocatable_bytes: Some(POST_SAVE_RESERVE_BYTES * 4),
            staging_allocatable_bytes: None,
            stable_object_identity: true,
            exceptional_transfer_approved: false,
            preplanned_root_names: None,
        },
    )
    .await
    .unwrap();
    let accept = plan.create_initial_accept(&offer).unwrap();
    let identity = accept.identity;
    let file_index = usize::from(in_directory);
    let entry = &offer.manifest.entries[file_index];
    let start = EntryStartV2 {
        identity,
        entry_id: entry.entry_id,
        encoding: EntryEncodingV2::Identity,
        plaintext_block_bytes: DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
    };
    let block = EntryBlockV2 {
        identity,
        entry_id: entry.entry_id,
        block_index: 0,
        plaintext_offset: 0,
        plaintext_length: FILE_BYTES.len() as u32,
        encoded_bytes: FILE_BYTES.to_vec(),
    };
    let store = ReceiverDataPlaneStoreV2::new(temporary.path().join("data"));
    {
        let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept).unwrap();
        let mut sink = LocalDestinationProviderV2::new(plan.clone(), offer.manifest.clone())
            .await
            .unwrap();
        let mut journal = store.begin_journal(&ledger).await.unwrap();
        if in_directory {
            sink.stage_directory(&offer.manifest.entries[0])
                .await
                .unwrap();
            let parent = &mut ledger.entries[0];
            parent.start = Some(EntryStartV2 {
                entry_id: 0,
                ..start
            });
            parent.arbiter = EntryArbiterV2::PayloadCompleteChosen;
            parent.completion = Some(EntryCompleteV2 {
                identity,
                entry_id: 0,
                final_size: 0,
                final_digest: empty_digest(),
                completion_choice: EntryCompletionChoiceV2::PayloadComplete,
            });
            journal.append(parent).await.unwrap();
        }
        ledger.entries[file_index].start = Some(start);
        journal
            .append(&mut ledger.entries[file_index])
            .await
            .unwrap();
        sink.begin_entry(entry, start, 0).await.unwrap();
        sink.write_block(entry, &block).await.unwrap();
        // Crash after sync_data but before the first block checkpoint.
    }

    let mut ledger = store.load(identity).await.unwrap().unwrap();
    ledger.validate(&offer.manifest).unwrap();
    let mut sink = LocalDestinationProviderV2::new(plan, offer.manifest.clone())
        .await
        .unwrap();
    sink.reconcile_resume(&mut ledger, &store).await.unwrap();
    assert_eq!(
        ledger.resume_status().entries[file_index].next_plaintext_block,
        0
    );
    sink.begin_entry(entry, start, 0).await.unwrap();
    sink.write_block(entry, &block).await.unwrap();
    sink.verify_payload(entry, ContentDigestV2(*blake3::hash(FILE_BYTES).as_bytes()))
        .await
        .unwrap();
}

#[test]
fn identity_block_reuses_storage_and_validates_length() {
    let bytes = crate::test_support::FILE_BYTES.to_vec();
    let original = bytes.as_ptr();
    let encoded_bytes = encode_block(EntryEncodingV2::Identity, bytes).unwrap();
    assert_eq!(encoded_bytes.as_ptr(), original);
    let block = EntryBlockV2 {
        identity: accept(&offer()).identity,
        entry_id: 0,
        block_index: 0,
        plaintext_offset: 0,
        plaintext_length: encoded_bytes.len() as u32,
        encoded_bytes,
    };
    let mut decoded = decode_block(EntryEncodingV2::Identity, block).unwrap();
    assert_eq!(decoded.encoded_bytes.as_ptr(), original);
    assert_eq!(decoded.encoded_bytes, crate::test_support::FILE_BYTES);
    decoded.plaintext_length += 1;
    assert!(matches!(
        decode_block(EntryEncodingV2::Identity, decoded),
        Err(ManifestV2DataError::InvalidCompressedBlock)
    ));
}

#[tokio::test]
async fn receiver_journal_replays_complete_entries_and_compacts_on_restart() {
    let offer = offer();
    let accept = accept(&offer);
    let id = accept.identity;
    let temporary = tempdir().unwrap();
    let store = ReceiverDataPlaneStoreV2::new(temporary.path());
    let path = store.ledger_path(id);
    let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept).unwrap();
    // A pre-journal snapshot has no trailing newline.
    fs::write(&path, serde_json::to_vec(&ledger).unwrap())
        .await
        .unwrap();
    let original = store.load(id).await.unwrap().unwrap();
    let mut journal = store.begin_journal(&original).await.unwrap();
    ledger.entries[0].start = Some(EntryStartV2 {
        identity: id,
        entry_id: 0,
        encoding: EntryEncodingV2::Identity,
        plaintext_block_bytes: DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
    });
    journal.append(&mut ledger.entries[0]).await.unwrap();
    ledger.entries[0].next_plaintext_block = 1;
    ledger.entries[0].plaintext_bytes = offer.manifest.entries[0].plaintext_size;
    journal.append(&mut ledger.entries[0]).await.unwrap();
    drop(journal);
    let mut bytes = fs::read(&path).await.unwrap();
    bytes.extend_from_slice(br#"{"entry_id":0,"start":"#);
    fs::write(&path, bytes).await.unwrap();
    let restored = store.load(id).await.unwrap().unwrap();
    restored.validate(&offer.manifest).unwrap();
    assert_eq!(restored.entries, ledger.entries);
    drop(store.begin_journal(&restored).await.unwrap());
    let compacted = fs::read(&path).await.unwrap();
    let snapshot: ReceiverDataPlaneLedgerV2 = serde_json::from_slice(&compacted).unwrap();
    assert_eq!(snapshot.entries, ledger.entries);
}

#[tokio::test]
async fn receiver_journal_rejects_invalid_committed_records() {
    let offer = offer();
    let accept = accept(&offer);
    let id = accept.identity;
    let temporary = tempdir().unwrap();
    let store = ReceiverDataPlaneStoreV2::new(temporary.path());
    let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept).unwrap();
    let mut journal = store.begin_journal(&ledger).await.unwrap();
    ledger.entries[0].entry_id = 1;
    journal.append(&mut ledger.entries[0]).await.unwrap();
    drop(journal);
    assert!(matches!(
        store.load(id).await,
        Err(ManifestV2DataError::InvalidLedger(_))
    ));
    let mut bytes = fs::read(store.ledger_path(id)).await.unwrap();
    let first_delta = bytes.iter().position(|&byte| byte == b'\n').unwrap() + 1;
    bytes[first_delta] = b'!';
    fs::write(store.ledger_path(id), bytes).await.unwrap();
    assert!(matches!(
        store.load(id).await,
        Err(ManifestV2DataError::Json(_))
    ));
}

#[tokio::test]
async fn deferred_digest_reads_one_source_stream_and_preserves_resume_and_reuse() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("stream.txt");
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    for (size, next, reuse, sent_blocks) in [
        (0, 0, false, 0),
        (block, 0, true, 0),
        (block + 7, 0, false, 2),
        (block + 7, 1, false, 1),
        (block + 7, 2, false, 0),
        (block + 7, 0, true, 1),
    ] {
        let mut bytes = vec![b'a'; size];
        if size > block {
            bytes[block..].fill(b'b');
        }
        fs::write(&path, &bytes).await.unwrap();
        let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Smart).unwrap();
        job.add_local_path(path.clone()).await.unwrap();
        job.prepare_all().await.unwrap();
        let offer = build_manifest_offer_v2(job.seal_for_send().unwrap().clone()).unwrap();
        let record = SenderDeliveryRecordV2::new(&offer);
        let entry = &offer.manifest.entries[0];
        assert_eq!(entry.content_digest, EntryContentDigestV2::Deferred);
        let source = job.source_for_sealed_entry(0).unwrap();
        let opens = source.opens.clone();
        let mut connection = CapturingConnection {
            reuse,
            ..Default::default()
        };
        let resumed = (next * block as u64).min(size as u64);
        let mut completed = resumed;
        let result = send_file(
            &mut connection,
            record.identity(),
            entry,
            EntryPlanV2 {
                entry_id: 0,
                disposition: EntryDispositionV2::ReceivePayload,
                next_plaintext_block: next,
            },
            source,
            EntryEncodingV2::Zstd,
            FileTransferProgress {
                possible_reuse: true,
                smart: None,
                repair: None,
                prefix_cache: None,
                completed_plaintext_bytes: &mut completed,
                total_plaintext_bytes: size as u64,
                sink: &RecordingProgress::default(),
                resumed_entry_bytes: resumed,
            },
        )
        .await
        .unwrap();
        assert_eq!(opens.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            result.final_digest,
            ContentDigestV2(*blake3::hash(&bytes).as_bytes())
        );
        assert_eq!(
            result.completion_choice == EntryCompletionChoiceV2::ReuseChosen,
            reuse
        );
        assert_eq!(completed, size as u64);
        assert_eq!(
            connection
                .sent
                .iter()
                .filter(|f| matches!(f, ManifestV2Frame::EntryBlock(_)))
                .count(),
            sent_blocks
        );
        assert_eq!(
            connection
                .sent
                .iter()
                .filter(|f| matches!(f, ManifestV2Frame::EntryContentDigest(_)))
                .count(),
            1
        );
    }
}

// Models a process exit after a staged write with a separately committed ledger.
struct StagedFile {
    _directory: tempfile::TempDir,
    offer: ManifestOfferV2,
    plan: DestinationWritePlanV2,
    store: ReceiverDataPlaneStoreV2,
    ledger: ReceiverDataPlaneLedgerV2,
    path: PathBuf,
}

impl StagedFile {
    async fn new(bytes: &[u8], committed: usize, complete: bool) -> Self {
        let directory = tempdir().unwrap();
        let mut manifest = offer().manifest;
        let digest = ContentDigestV2(*blake3::hash(bytes).as_bytes());
        manifest.entries[0].plaintext_size = bytes.len() as u64;
        manifest.entries[0].content_digest = EntryContentDigestV2::Deferred;
        manifest.totals.total_plaintext_bytes = bytes.len() as u64;
        let offer = build_manifest_offer_v2(manifest).unwrap();
        let plan = DestinationWritePlanV2::create(
            &offer,
            DestinationRequestV2 {
                target_directory: directory.path().join("received"),
                copy_staging_directory: None,
                decision: DestinationDecisionV2::UseDirectSave,
                target_allocatable_bytes: Some(POST_SAVE_RESERVE_BYTES * 4),
                staging_allocatable_bytes: None,
                stable_object_identity: true,
                exceptional_transfer_approved: false,
                preplanned_root_names: None,
            },
        )
        .await
        .unwrap();
        let path = directory
            .path()
            .join("received/.envoix-staging-v2")
            .join(
                offer
                    .manifest
                    .job_id
                    .0
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
            )
            .join("root-0");
        fs::write(&path, bytes).await.unwrap();
        let accept = plan.create_initial_accept(&offer).unwrap();
        let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept).unwrap();
        let identity = ledger.identity;
        let checkpoint = &mut ledger.entries[0];
        checkpoint.start = Some(EntryStartV2 {
            identity,
            entry_id: 0,
            encoding: EntryEncodingV2::Identity,
            plaintext_block_bytes: DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
        });
        checkpoint.plaintext_bytes = committed as u64;
        checkpoint.next_plaintext_block =
            (committed as u64).div_ceil(u64::from(DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES));
        if complete {
            checkpoint.content_digest = Some(digest);
            checkpoint.arbiter = EntryArbiterV2::PayloadCompleteChosen;
            checkpoint.completion = Some(EntryCompleteV2 {
                identity,
                entry_id: 0,
                final_size: committed as u64,
                final_digest: digest,
                completion_choice: EntryCompletionChoiceV2::PayloadComplete,
            });
        }
        let store = ReceiverDataPlaneStoreV2::new(directory.path().join("data"));
        store.save(&ledger).await.unwrap();
        Self {
            _directory: directory,
            offer,
            plan,
            store,
            ledger,
            path,
        }
    }

    async fn interrupted(bytes: &[u8], blocks: usize, complete: bool) -> Self {
        let mut staged = Self::new(bytes, 0, false).await;
        let sink = staged.reopen().await.unwrap();
        staged
            .interrupt_after(sink, bytes, 0..blocks, complete)
            .await;
        staged
    }

    async fn interrupt_after(
        &mut self,
        mut sink: LocalDestinationProviderV2,
        bytes: &[u8],
        indices: std::ops::Range<usize>,
        complete: bool,
    ) {
        let (sender, mut receiver) = connection_pair();
        receiver.repair = !self.ledger.repairs.is_empty();
        let start = self.ledger.entries[0].start.unwrap();
        sender.queue_blocks(start, bytes, indices, complete);
        sender.cancel_job(start.identity);
        let err = ManifestV2DataPlane::receive(
            &self.offer,
            &mut self.ledger,
            &self.store,
            &mut sink,
            &mut receiver,
            &RecordingProgress::default(),
            &NoopManifestV2ResultGate,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ManifestV2DataError::UnexpectedFrame(_)),
            "{err}"
        );
        assert_eq!(self.ledger.entries[0].completion.is_some(), complete);
    }

    async fn propose_and_interrupt(
        &mut self,
        digest: ContentDigestV2,
    ) -> Result<EntryDigestDecisionV2, ManifestV2DataError> {
        let mut sink = self.reopen().await.unwrap();
        let (mut sender, mut receiver) = connection_pair();
        sender.queue(ManifestV2Frame::EntryStart(
            self.ledger.entries[0].start.unwrap(),
        ));
        sender.queue(ManifestV2Frame::EntryContentDigest(
            EntryContentDigestFrameV2 {
                identity: self.ledger.identity,
                entry_id: 0,
                digest,
                decision: EntryDigestDecisionV2::Proposed,
            },
        ));
        sender.cancel_job(self.ledger.identity);
        let result = ManifestV2DataPlane::receive(
            &self.offer,
            &mut self.ledger,
            &self.store,
            &mut sink,
            &mut receiver,
            &RecordingProgress::default(),
            &NoopManifestV2ResultGate,
        )
        .await;

        match result {
            Err(ManifestV2DataError::UnexpectedFrame("peer canceled entry")) => {}
            Err(error) => return Err(error),
            Ok(_) => panic!("interrupted before payload"),
        }
        let ManifestV2Frame::EntryContentDigest(reply) = sender.incoming.try_recv().unwrap() else {
            panic!("expected digest response");
        };
        assert_eq!(reply.digest, digest);
        Ok(reply.decision)
    }

    async fn damage(&self, offset: u64) {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(&self.path)
            .await
            .unwrap();
        file.seek(std::io::SeekFrom::Start(offset)).await.unwrap();
        file.write_all(&[0xff]).await.unwrap();
        file.sync_all().await.unwrap();
    }

    async fn reopen(&mut self) -> Result<LocalDestinationProviderV2, ManifestV2DataError> {
        self.reopen_with_repair(false).await
    }

    async fn reopen_with_repair(
        &mut self,
        enabled: bool,
    ) -> Result<LocalDestinationProviderV2, ManifestV2DataError> {
        self.ledger = self.store.load(self.ledger.identity).await?.unwrap();
        self.ledger.validate(&self.offer.manifest)?;
        let mut sink =
            LocalDestinationProviderV2::new(self.plan.clone(), self.offer.manifest.clone()).await?;
        sink.reconcile_resume_with_repair(&mut self.ledger, &self.store, enabled)
            .await?;
        Ok(sink)
    }
}

#[tokio::test]
async fn single_block_completion_is_one_durable_delta_when_ready() {
    let bytes = crate::test_support::FILE_BYTES;
    for complete in [true, false] {
        let mut staged = StagedFile::interrupted(bytes, 1, complete).await;
        let journal = fs::read_to_string(staged.store.ledger_path(staged.ledger.identity))
            .await
            .unwrap();
        // Snapshot, EntryStart and either the complete file or its resumable block.
        assert_eq!(journal.lines().count(), 3);
        let restored = staged
            .store
            .load(staged.ledger.identity)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.entries, staged.ledger.entries);
        staged.reopen().await.unwrap();
        let entry = &staged.ledger.entries[0];
        assert_eq!(entry.next_plaintext_block, 1);
        assert_eq!(entry.completion.is_some(), complete);
        assert_eq!(entry.plaintext_bytes, bytes.len() as u64);
    }
}

#[tokio::test]
async fn single_block_retires_invalid_contents_with_an_immediate_or_delayed_completion() {
    for ready in [true, false] {
        let bytes = crate::test_support::FILE_BYTES;
        let mut staged = StagedFile::new(bytes, 0, false).await;
        let mut sink = staged.reopen().await.unwrap();
        let identity = staged.ledger.identity;
        let (sender, mut receiver) = connection_pair();
        sender.queue_blocks(staged.ledger.entries[0].start.unwrap(), bytes, 0..1, false);
        let complete = || {
            sender.queue(ManifestV2Frame::EntryComplete(EntryCompleteV2 {
                identity,
                entry_id: 0,
                final_size: bytes.len() as u64,
                final_digest: ContentDigestV2([0; 32]),
                completion_choice: EntryCompletionChoiceV2::PayloadComplete,
            }))
        };

        if ready {
            complete();
        }
        let progress = RecordingProgress::default();
        let receive = ManifestV2DataPlane::receive(
            &staged.offer,
            &mut staged.ledger,
            &staged.store,
            &mut sink,
            &mut receiver,
            &progress,
            &NoopManifestV2ResultGate,
        );
        let delayed = async {
            if !ready {
                // The sender withholds completion until it sees a durable block.
                let mut payload = progress.payload.subscribe();
                payload.wait_for(|bytes| *bytes > 0).await.unwrap();
                let saved = staged.store.load(identity).await.unwrap().unwrap();
                assert_eq!(saved.entries[0].next_plaintext_block, 1);
                assert!(saved.entries[0].completion.is_none());
                complete();
            }
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(receive, delayed)
        })
        .await
        .expect("a slow peer must not hold back a durable block");
        assert!(matches!(result, Err(ManifestV2DataError::FinalMismatch)));
        let retired = staged.store.load(identity).await.unwrap().unwrap();
        assert_eq!(retired.entries[0].next_plaintext_block, 0);
        assert!(retired.entries[0].completion.is_none());
        assert!(retired.entries[0].payload_retired);
        assert_eq!(
            *progress.phases.lock().unwrap(),
            [ManifestV2ProgressPhase::Transferring]
        );
        if ready {
            assert_eq!(*progress.payload.borrow(), 0);
        }
    }
}

#[tokio::test]
async fn resume_preserves_committed_blocks_after_an_unjournaled_tail() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let bytes = vec![7; block + 73];
    let mut staged = StagedFile::new(&bytes, block, false).await;
    staged.reopen().await.unwrap();
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 1);
    assert_eq!(fs::read(&staged.path).await.unwrap().len(), block);
    staged.reopen().await.unwrap();
    assert_eq!(staged.ledger.entries[0].plaintext_bytes, block as u64);
}

#[tokio::test]
async fn resume_rechecks_completed_staging_and_keeps_the_committed_digest() {
    let original = b"original";
    let mut staged = StagedFile::new(original, original.len(), true).await;
    staged.reopen().await.unwrap();
    assert!(staged.ledger.entries[0].completion.is_some());
    fs::write(&staged.path, b"modified").await.unwrap();
    staged.reopen().await.unwrap();
    let entry = &staged.ledger.entries[0];
    assert_eq!(entry.arbiter, EntryArbiterV2::PayloadOpen);
    assert_eq!(entry.next_plaintext_block, 0);
    assert_eq!(
        entry.content_digest,
        Some(ContentDigestV2(*blake3::hash(original).as_bytes()))
    );
    assert!(entry.completion.is_none());
    assert!(staged.ledger.requires_authenticated_resume());
    staged.reopen().await.unwrap();
    assert!(staged.ledger.requires_authenticated_resume());
    assert!(!staged.plan.target_path_for_root(0).unwrap().exists());
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn resume_does_not_truncate_linked_files() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let mut staged = StagedFile::new(&vec![9; block + 1], block, false).await;
    let external = staged._directory.path().join("external");
    fs::rename(&staged.path, &external).await.unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&external, &staged.path).unwrap();
        assert!(staged.reopen().await.is_err());
        fs::remove_file(&staged.path).await.unwrap();
    }
    fs::hard_link(&external, &staged.path).await.unwrap();
    assert!(staged.reopen().await.is_err());
    assert_eq!(
        fs::metadata(external).await.unwrap().len(),
        block as u64 + 1
    );
}

#[tokio::test]
async fn resume_rewinds_a_torn_block_to_a_durable_boundary() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let mut staged = StagedFile::new(&vec![5; block * 2 + 1], block * 2, false).await;
    fs::OpenOptions::new()
        .write(true)
        .open(&staged.path)
        .await
        .unwrap()
        .set_len(block as u64 + 43)
        .await
        .unwrap();
    staged.reopen().await.unwrap();
    assert_eq!(
        fs::metadata(&staged.path).await.unwrap().len(),
        block as u64
    );
    staged.reopen().await.unwrap();
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 1);
}

#[test]
fn inconsistent_local_offsets_and_digests_cannot_authorize_a_resume() {
    let offer = offer();
    let mut ledger = ReceiverDataPlaneLedgerV2::new(&offer, accept(&offer)).unwrap();
    ledger.entries[0].plaintext_bytes = 1;
    assert!(ledger.validate(&offer.manifest).is_err());
    ledger.entries[0].plaintext_bytes = 0;
    ledger.entries[0].content_digest = None;
    assert!(ledger.validate(&offer.manifest).is_err());
}

#[tokio::test]
async fn indexed_resume_preserves_only_verified_prefix_for_legacy_peers() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let bytes = vec![7; 3 * block + 21];
    for complete in [false, true] {
        let mut staged =
            StagedFile::interrupted(&bytes, if complete { 4 } else { 3 }, complete).await;
        staged.damage(block as u64 + 11).await;
        staged.reopen().await.unwrap();
        assert_eq!(staged.ledger.entries[0].next_plaintext_block, 1);
        assert_eq!(
            fs::metadata(&staged.path).await.unwrap().len(),
            block as u64
        );
        assert!(staged.ledger.entries[0].completion.is_none());
        staged.reopen().await.unwrap();
        assert_eq!(staged.ledger.entries[0].next_plaintext_block, 1);
    }
}

#[tokio::test]
async fn receiver_journal_logs_a_single_subtree_per_block_and_replays_the_last_partial_block() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    for tail in [0, 1, 1025] {
        let mut bytes = vec![0; 3 * block + tail];
        for (index, chunk) in bytes.chunks_mut(block).enumerate() {
            chunk.fill(19 + index as u8);
        }
        let count = bytes.len().div_ceil(block);
        let mut staged = StagedFile::interrupted(&bytes, count, false).await;
        let path = staged.store.ledger_path(staged.ledger.identity);
        let deltas = fs::read_to_string(&path).await.unwrap();
        assert_eq!(deltas.lines().count(), 2 + count);
        for line in deltas.lines().skip(2) {
            let delta: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(delta.get("block_hashes").is_none());
            assert_eq!(
                delta["last_block"]["cv"].as_array().unwrap().len(),
                blake3::OUT_LEN
            );
        }
        let mut sink = staged.reopen().await.unwrap();
        assert_eq!(staged.ledger.entries[0].block_hashes.len(), count);
        let entry = &staged.offer.manifest.entries[0];
        let start = staged.ledger.entries[0].start.unwrap();
        sink.begin_entry(entry, start, count as u64).await.unwrap();
        sink.verify_payload(entry, ContentDigestV2(*blake3::hash(&bytes).as_bytes()))
            .await
            .unwrap();
        staged.store.save(&staged.ledger).await.unwrap();
        let compacted = staged
            .store
            .load(staged.ledger.identity)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(compacted.entries, staged.ledger.entries);
        staged.damage(bytes.len() as u64 - 1).await;
        staged.reopen().await.unwrap();
        assert_eq!(
            staged.ledger.entries[0].next_plaintext_block,
            count as u64 - 1
        );
        assert_eq!(staged.ledger.entries[0].block_hashes.len(), count - 1);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn changed_file_after_resume_cannot_inherit_the_validated_tree() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let mut staged = StagedFile::interrupted(&vec![2; 2 * block + 7], 2, false).await;
    let mut sink = staged.reopen().await.unwrap();
    let replacement = staged.path.with_extension("new");
    fs::write(&replacement, vec![3; 2 * block]).await.unwrap();
    fs::rename(replacement, &staged.path).await.unwrap();
    assert!(
        sink.begin_entry(
            &staged.offer.manifest.entries[0],
            staged.ledger.entries[0].start.unwrap(),
            2
        )
        .await
        .is_err()
    );
    staged.reopen().await.unwrap();
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 0);
}

#[tokio::test]
async fn interrupted_repairs_revalidate_suffix_across_holes_and_commit_exact_tail_length() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let mut bytes = vec![0; 5 * block + 73];
    for (index, chunk) in bytes.chunks_mut(block).enumerate() {
        chunk.fill(20 + index as u8);
    }
    let mut staged = StagedFile::interrupted(&bytes, 6, true).await;
    staged.damage(0).await;
    staged.damage(2 * block as u64 + 4).await;
    staged.reopen_with_repair(true).await.unwrap();
    let expected = RepairBitmapV2 {
        entry_id: 0,
        first_block: 0,
        verified: vec![0b11_1010],
    };
    assert_eq!(staged.ledger.repairs, std::slice::from_ref(&expected));
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 0);
    assert!(staged.ledger.entries[0].repairing_completed);
    assert!(
        staged
            .store
            .load(staged.ledger.identity)
            .await
            .unwrap()
            .unwrap()
            .repairs
            .is_empty()
    );
    // Crash before block zero is repaired. The suffix must be checked again.
    let sink = staged.reopen_with_repair(true).await.unwrap();
    assert_eq!(staged.ledger.repairs, [expected]);
    staged.interrupt_after(sink, &bytes, 0..1, false).await;
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 2);
    // A new damaged block appeared in an area once advertised as verified.
    staged.damage(4 * block as u64 + 2).await;
    let sink = staged.reopen_with_repair(true).await.unwrap();
    assert_eq!(
        staged.ledger.repairs,
        [RepairBitmapV2 {
            entry_id: 0,
            first_block: 2,
            verified: vec![0b1010]
        }]
    );
    assert_eq!(
        resume_plaintext_bytes(
            &staged.offer.manifest,
            &staged.ledger.resume_status(),
            &staged.ledger.repairs
        )
        .unwrap(),
        (3 * block + 73) as u64
    );
    staged.interrupt_after(sink, &bytes, 2..3, false).await;
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 4);
    let sink = staged.reopen_with_repair(true).await.unwrap();
    staged.interrupt_after(sink, &bytes, 4..5, true).await;
    assert_eq!(staged.ledger.entries[0].plaintext_bytes, bytes.len() as u64);
    staged.reopen_with_repair(true).await.unwrap();
    assert!(staged.ledger.repairs.is_empty());
    assert_eq!(
        staged.ledger.entries[0].arbiter,
        EntryArbiterV2::PayloadCompleteChosen
    );
    assert_eq!(fs::read(&staged.path).await.unwrap(), bytes);
}

#[tokio::test]
async fn interrupted_repair_can_downgrade_to_a_contiguous_peer() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let bytes = vec![77; 3 * block + 41];
    let mut staged = StagedFile::interrupted(&bytes, 3, false).await;
    staged.damage(block as u64).await;
    staged.reopen_with_repair(true).await.unwrap();
    assert_eq!(staged.ledger.repairs.len(), 1);
    let sink = staged.reopen().await.unwrap();
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 1);
    assert_eq!(staged.ledger.entries[0].block_hashes.len(), 1);
    assert!(staged.ledger.repairs.is_empty());
    assert_eq!(
        fs::metadata(&staged.path).await.unwrap().len(),
        block as u64
    );
    staged.interrupt_after(sink, &bytes, 1..4, true).await;
    assert_eq!(fs::read(&staged.path).await.unwrap(), bytes);
}

#[tokio::test]
async fn repair_rejects_bits_past_eof_and_cannot_be_forced_on_a_legacy_connection() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let bytes = vec![9; 2 * block + 5];
    let mut staged = StagedFile::interrupted(&bytes, 3, true).await;
    staged.damage(block as u64).await;
    let mut sink = staged.reopen_with_repair(true).await.unwrap();
    let mut invalid = staged.ledger.repairs.clone();
    invalid[0].verified[0] |= 4;
    assert!(
        validate_repair_ranges(&staged.offer.manifest, staged.ledger.accept(), &invalid).is_err()
    );
    let (_sender, mut receiver) = connection_pair();
    let result = ManifestV2DataPlane::receive(
        &staged.offer,
        &mut staged.ledger,
        &staged.store,
        &mut sink,
        &mut receiver,
        &RecordingProgress::default(),
        &NoopManifestV2ResultGate,
    )
    .await;
    assert!(matches!(
        result,
        Err(ManifestV2DataError::UnexpectedFrame(_))
    ));
}

#[tokio::test]
async fn compressed_repair_sends_only_holes_but_hashes_the_complete_stream() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("sample.txt");
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let mut bytes = vec![7; block * 5 + 39];
    for (index, chunk) in bytes.chunks_mut(block).enumerate() {
        chunk.fill(8 + index as u8);
    }
    fs::write(&path, &bytes).await.unwrap();
    let mut job = CanonicalTransferJob::new(CompressionPolicyV2::Always).unwrap();
    job.add_local_path(path.clone()).await.unwrap();
    job.prepare_all().await.unwrap();
    let offer = build_manifest_offer_v2(job.seal_for_send().unwrap().clone()).unwrap();
    let entry = &offer.manifest.entries[0];
    let identity = SenderDeliveryRecordV2::new(&offer).identity();
    let map = RepairBitmapV2 {
        entry_id: 0,
        first_block: 1,
        verified: vec![0b1_1010],
    };
    let plan = EntryPlanV2 {
        entry_id: 0,
        disposition: EntryDispositionV2::ReceivePayload,
        next_plaintext_block: 1,
    };
    let cache = dir.path().join("prefix.b3");
    let key = sender_prefix::source_key(
        offer.structural_digest,
        0,
        &fs::metadata(&path).await.unwrap(),
    )
    .unwrap();
    let mut prefix = sender_prefix::Prefix::restore(&cache, key, 0, 0).await;
    for chunk in bytes.chunks_exact(block) {
        prefix.push(chunk).await;
    }
    drop(prefix);
    let original = fs::read(&cache).await.unwrap();
    for (corrupt, expected_reads) in [(None, 2), (Some(2), 3), (Some(1), 2), (Some(0), 3)] {
        let mut records = original.clone();
        if let Some(index) = corrupt {
            records[index * (2 * blake3::OUT_LEN)] ^= 1;
        }
        fs::write(&cache, records).await.unwrap();
        let source = job.source_for_sealed_entry(0).unwrap();
        let reads = source.bytes_read.clone();
        let mut connection = CapturingConnection::default();
        let resumed = block as u64 + verified_suffix_bytes(entry, 1, Some(&map));
        let mut completed = resumed;
        assert_eq!(resumed, (block * 3 + 39) as u64);
        let result = send_file(
            &mut connection,
            identity,
            entry,
            plan,
            source,
            EntryEncodingV2::Zstd,
            FileTransferProgress {
                possible_reuse: true,
                smart: None,
                prefix_cache: Some((&cache, offer.structural_digest)),
                repair: Some(&map),
                completed_plaintext_bytes: &mut completed,
                total_plaintext_bytes: entry.plaintext_size,
                sink: &RecordingProgress::default(),
                resumed_entry_bytes: resumed,
            },
        )
        .await
        .unwrap();
        let sent: Vec<_> = connection
            .sent
            .iter()
            .filter_map(|frame| match frame {
                ManifestV2Frame::EntryBlock(block) => Some(block.block_index),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [1, 3]);
        assert_eq!(completed, bytes.len() as u64);
        assert_eq!(
            result.final_digest,
            ContentDigestV2(*blake3::hash(&bytes).as_bytes())
        );
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::Relaxed),
            (expected_reads * block + 39) as u64
        );
        assert_eq!(fs::read(&cache).await.unwrap(), original);
    }
}

#[tokio::test]
async fn deferred_replay_keeps_continue_payload_when_a_matching_file_appears() {
    let bytes = b"unchanged";
    let digest = ContentDigestV2(*blake3::hash(bytes).as_bytes());
    let mut staged = StagedFile::new(bytes, 0, false).await;
    assert_eq!(
        staged.propose_and_interrupt(digest).await.unwrap(),
        EntryDigestDecisionV2::ContinuePayload
    );
    let path = staged.plan.target_path_for_root(0).unwrap();
    fs::write(&path, bytes).await.unwrap();
    assert_eq!(
        staged.propose_and_interrupt(digest).await.unwrap(),
        EntryDigestDecisionV2::ContinuePayload
    );
    let restored = staged
        .store
        .load(staged.ledger.identity)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.entries[0].arbiter, EntryArbiterV2::PayloadOpen);
    assert_eq!(fs::read(path).await.unwrap(), bytes);
}

#[tokio::test]
async fn repair_conflict_does_not_reset_an_already_committed_deferred_digest() {
    let bytes = b"original";
    let mut staged = StagedFile::new(bytes, bytes.len(), true).await;
    let digest = staged.ledger.entries[0].content_digest;
    staged.damage(0).await;
    let result = staged
        .propose_and_interrupt(ContentDigestV2([42; 32]))
        .await;
    assert!(matches!(result, Err(ManifestV2DataError::DigestConflict)));
    staged.reopen().await.unwrap();
    assert_eq!(staged.ledger.entries[0].content_digest, digest);
    assert!(staged.ledger.entries[0].repairing_completed);
}

#[tokio::test]
async fn resume_admission_never_credits_missing_or_damaged_blocks_and_remains_retryable() {
    let block = u64::from(DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES);
    let bytes = vec![7; (4 * block + 23) as usize];
    let mut staged = StagedFile::interrupted(&bytes, 3, false).await;
    staged.damage(block + 17).await;
    let mut budget = DestinationRequestV2 {
        target_directory: staged
            .plan
            .target_path_for_root(0)
            .unwrap()
            .parent()
            .unwrap()
            .to_owned(),
        copy_staging_directory: None,
        decision: DestinationDecisionV2::UseDirectSave,
        target_allocatable_bytes: Some(POST_SAVE_RESERVE_BYTES + 2 * block + 22),
        staging_allocatable_bytes: None,
        stable_object_identity: true,
        exceptional_transfer_approved: false,
        preplanned_root_names: None,
    };
    let mut sink =
        LocalDestinationProviderV2::new(staged.plan.clone(), staged.offer.manifest.clone())
            .await
            .unwrap();
    let err = sink
        .reconcile_and_admit_resume(&mut staged.ledger, &staged.store, &budget, true)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ManifestV2DataError::Destination(DestinationPlanErrorV2::InsufficientSpace {required,..})
        if required == POST_SAVE_RESERVE_BYTES + 2 * block + 23)
    );
    budget.target_allocatable_bytes = Some(POST_SAVE_RESERVE_BYTES + 2 * block + 23);
    staged.ledger = staged
        .store
        .load(staged.ledger.identity)
        .await
        .unwrap()
        .unwrap();
    sink.reconcile_and_admit_resume(&mut staged.ledger, &staged.store, &budget, true)
        .await
        .unwrap();
    assert_eq!(
        staged
            .ledger
            .local_progress(&staged.offer.manifest)
            .unwrap(),
        2 * block
    );
    fs::remove_file(&staged.path).await.unwrap();
    let err = sink
        .reconcile_and_admit_resume(&mut staged.ledger, &staged.store, &budget, true)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ManifestV2DataError::Destination(DestinationPlanErrorV2::InsufficientSpace {required,..})
        if required == POST_SAVE_RESERVE_BYTES + bytes.len() as u64)
    );
    assert!(staged.ledger.repairs.is_empty());
    assert_eq!(
        staged
            .ledger
            .local_progress(&staged.offer.manifest)
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn finalization_rechecks_a_recovered_completion_before_publish() {
    let block = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as usize;
    let bytes = vec![0x35; 2 * block + 47];
    let mut staged = StagedFile::interrupted(&bytes, 3, true).await;
    let mut sink = staged.reopen_with_repair(true).await.unwrap();
    let verified = [VerifiedEntryV2 {
        entry_id: 0,
        final_digest: staged.ledger.entries[0].content_digest,
        completion_choice: EntryCompletionChoiceV2::PayloadComplete,
    }];
    staged.damage(block as u64).await;
    assert!(matches!(
        sink.commit_job(&staged.offer.manifest, &verified).await,
        Err(ManifestV2DataError::FinalMismatch)
    ));
    let target = staged.plan.target_path_for_root(0).unwrap();
    assert!(!target.exists());
    let sink = staged.reopen_with_repair(true).await.unwrap();
    assert_eq!(staged.ledger.entries[0].next_plaintext_block, 1);
    assert_eq!(staged.ledger.repairs[0].last_verified(), Some(2));
    staged.interrupt_after(sink, &bytes, 1..2, true).await;
    let mut sink = staged.reopen().await.unwrap();
    sink.commit_job(&staged.offer.manifest, &verified)
        .await
        .unwrap();
    assert_eq!(fs::read(target).await.unwrap(), bytes);
}
