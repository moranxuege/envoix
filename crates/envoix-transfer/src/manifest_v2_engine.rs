//! Sequential Manifest v2 identity data plane.

#[path = "sender_prefix.rs"]
mod sender_prefix;
#[path = "smart_compression.rs"]
mod smart_compression;

use smart_compression::SmartCompression;

use std::path::{Path, PathBuf};
use tokio::io::AsyncSeekExt;

use async_trait::async_trait;
use envoix_error::CoreError;
use envoix_protocol::manifest_v2::{
    CompressionPolicyV2, ContentDigestV2, DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
    EntryContentDigestV2, MAX_MANIFEST_V2_BLOCK_ENCODED_BYTES,
    MAX_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES, ManifestEntryKindV2, ManifestEntryV2, ManifestOfferV2,
    ManifestV2, build_manifest_offer_v2,
};
use envoix_protocol::manifest_v2_frames::{
    EntryArbiterV2, EntryBlockV2, EntryCompleteV2, EntryCompletionChoiceV2,
    EntryContentDigestFrameV2, EntryDigestDecisionV2, EntryDispositionV2, EntryEncodingV2,
    EntryResultKindV2, EntryResultV2, EntryStartV2, JobCompleteV2, JobGenerationV2,
    ManifestAcceptV2, ManifestV2Frame, ManifestV2FrameCodecError, ManifestV2FrameConnection,
    RepairBitmapV2, ResumeEntryV2, ResumeRequestV2, ResumeStatusV2,
    canonical_manifest_v2_frame_body_digest, encode_manifest_v2_frame,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::{
    CanonicalTransferJob, DeliveryAuthorityErrorV2, DestinationPlanErrorV2,
    ManifestV2DeliveryAuthority, PreparedFileSource, SenderDeliveryRecordV2, SenderDeliveryStoreV2,
    SenderTransferPhaseV2, TransferJobError, TransferStage, delivery_v2::initial_entry_encoding,
};

const RECEIVER_DATA_PLANE_SCHEMA_VERSION: u16 = 1;
const LEGACY_SMART_COMPRESSION_SAMPLE_BYTES: usize = 64 * 1024;
const ZSTD_COMPRESSION_LEVEL: i32 = 3;
#[derive(Debug, Error)]
pub enum ManifestV2DataError {
    #[error("Manifest v2 job must be sealed before sending")]
    JobNotSealed,
    #[error("unexpected Manifest v2 frame while {0}")]
    UnexpectedFrame(&'static str),
    #[error("Manifest v2 frame belongs to another job or generation")]
    IdentityMismatch,
    #[error("Manifest v2 Accept does not match the sealed offer")]
    AcceptMismatch,
    #[error("Manifest v2 entry order is invalid")]
    EntryOrder,
    #[error("Manifest v2 block order, offset, or size is invalid")]
    BlockOrder,
    #[error("Manifest v2 digest changed after it was committed")]
    DigestConflict,
    #[error("Manifest v2 final size or digest did not verify")]
    FinalMismatch,
    #[error("Manifest v2 entry encoding is not available")]
    UnsupportedEncoding,
    #[error("Manifest v2 compressed block is invalid or exceeds its plaintext bound")]
    InvalidCompressedBlock,
    #[error("Manifest v2 reuse requires a stable receiver object and known digest")]
    ReuseUnavailable,
    #[error("Manifest v2 durable ledger is inconsistent: {0}")]
    InvalidLedger(String),
    #[error("Manifest v2 arithmetic overflow")]
    ArithmeticOverflow,
    #[error(transparent)]
    Job(#[from] TransferJobError),
    #[error(transparent)]
    Codec(#[from] ManifestV2FrameCodecError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Destination(#[from] DestinationPlanErrorV2),
    #[error("destination provider violated its result contract: {0}")]
    DestinationContract(String),
    #[error(transparent)]
    Delivery(#[from] DeliveryAuthorityErrorV2),
    #[error("internal data-plane task failed: {0}")]
    Internal(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedEntryV2 {
    pub entry_id: u32,
    pub result: EntryResultKindV2,
    pub final_component_override: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifiedEntryV2 {
    pub entry_id: u32,
    pub final_digest: Option<ContentDigestV2>,
    pub completion_choice: EntryCompletionChoiceV2,
}

#[async_trait]
pub trait ManifestV2PayloadSink: Send {
    /// Reopens or creates the receiver-owned incomplete object and reconstructs
    /// any transient verification state through `next_plaintext_block`.
    async fn begin_entry(
        &mut self,
        entry: &ManifestEntryV2,
        start: EntryStartV2,
        next_plaintext_block: u64,
    ) -> Result<(), ManifestV2DataError>;

    /// Writes, decode-verifies, hashes, and durably flushes exactly one complete
    /// plaintext block before returning.
    async fn write_block(
        &mut self,
        entry: &ManifestEntryV2,
        block: &EntryBlockV2,
    ) -> Result<(), ManifestV2DataError>;

    /// Optional local acceleration for the block just flushed. Custom sinks
    /// without a durable block index retain contiguous v2 resume semantics.
    fn block_checkpoint(&self, _entry_id: u32) -> Option<ReceiverBlockCheckpointV2> {
        None
    }

    /// Returns true only after a stable opened existing object has been chosen
    /// and that arbiter effect is durable in the destination provider.
    async fn try_choose_reuse(
        &mut self,
        entry: &ManifestEntryV2,
        digest: ContentDigestV2,
    ) -> Result<bool, ManifestV2DataError>;

    async fn verify_payload(
        &mut self,
        entry: &ManifestEntryV2,
        final_digest: ContentDigestV2,
    ) -> Result<(), ManifestV2DataError>;

    async fn stage_directory(&mut self, entry: &ManifestEntryV2)
    -> Result<(), ManifestV2DataError>;

    /// Finalizes every root only after all entry payloads are verified. The
    /// returned dense result set is not sent until the caller durably records it.
    async fn commit_job(
        &mut self,
        manifest: &ManifestV2,
        verified_entries: &[VerifiedEntryV2],
    ) -> Result<Vec<SavedEntryV2>, ManifestV2DataError>;

    /// The destination gate succeeded and the whole result set is durable.
    /// Cleanup is idempotent and may not turn a saved transfer into a failure.
    async fn results_persisted(&mut self, _results: &[EntryResultV2]) {}

    async fn retire_payload(&mut self, entry: &ManifestEntryV2) -> Result<(), ManifestV2DataError>;
}

/// Receiver-local BLAKE3 subtree and optional file revision for one durable write.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReceiverBlockCheckpointV2 {
    pub(crate) index: u64,
    pub(crate) cv: [u8; blake3::OUT_LEN],
    pub(crate) stamp: Option<ContentDigestV2>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReceiverEntryCheckpointV2 {
    entry_id: u32,
    start: Option<EntryStartV2>,
    arbiter: EntryArbiterV2,
    next_plaintext_block: u64,
    plaintext_bytes: u64,
    content_digest: Option<ContentDigestV2>,
    completion: Option<EntryCompleteV2>,
    result: Option<EntryResultV2>,
    payload_retired: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    repairing_completed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    block_hashes: Vec<[u8; blake3::OUT_LEN]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_block: Option<ReceiverBlockCheckpointV2>,
}

impl ReceiverEntryCheckpointV2 {
    fn record_block(&mut self, block: Option<ReceiverBlockCheckpointV2>) {
        self.last_block = block;
        match block {
            Some(block) if block.index == self.block_hashes.len() as u64 => {
                self.block_hashes.push(block.cv);
            }
            Some(block) if block.index < self.block_hashes.len() as u64 => {
                self.block_hashes[block.index as usize] = block.cv;
            }
            // No index in an older sink, or a gap in a disposable cache.
            _ => {
                self.last_block = None;
                self.block_hashes = Vec::new();
            }
        }
    }

    fn block_bytes(&self) -> u64 {
        u64::from(
            self.start
                .map_or(DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES, |start| {
                    start.plaintext_block_bytes
                }),
        )
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiverDataPlaneLedgerV2 {
    schema_version: u16,
    identity: JobGenerationV2,
    manifest_digest: ContentDigestV2,
    accept: ManifestAcceptV2,
    accept_body_digest: ContentDigestV2,
    entries: Vec<ReceiverEntryCheckpointV2>,
    // Never trust a persisted skip decision. Rebuild from local staging on every reconnect.
    #[serde(skip)]
    pub(crate) repairs: Vec<RepairBitmapV2>,
    sender_completion_set_digest: Option<ContentDigestV2>,
}

impl std::fmt::Debug for ReceiverDataPlaneLedgerV2 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReceiverDataPlaneLedgerV2")
            .field("identity", &self.identity)
            .field("manifest_digest", &self.manifest_digest)
            .field("entry_count", &self.entries.len())
            .field(
                "completed_entries",
                &self
                    .entries
                    .iter()
                    .filter(|entry| entry.result.is_some())
                    .count(),
            )
            .finish()
    }
}

impl ReceiverDataPlaneLedgerV2 {
    pub fn new(
        offer: &ManifestOfferV2,
        accept: ManifestAcceptV2,
    ) -> Result<Self, ManifestV2DataError> {
        validate_accept(offer, &accept)?;
        let accept_body_digest =
            canonical_manifest_v2_frame_body_digest(&ManifestV2Frame::Accept(accept.clone()))?;
        let entries = offer
            .manifest
            .entries
            .iter()
            .map(|entry| ReceiverEntryCheckpointV2 {
                entry_id: entry.entry_id,
                start: None,
                arbiter: EntryArbiterV2::PayloadOpen,
                next_plaintext_block: accept.entry_plans[entry.entry_id as usize]
                    .next_plaintext_block,
                plaintext_bytes: accept.entry_plans[entry.entry_id as usize]
                    .next_plaintext_block
                    .saturating_mul(DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64)
                    .min(entry.plaintext_size),
                content_digest: match entry.content_digest {
                    EntryContentDigestV2::Known(digest) => Some(digest),
                    EntryContentDigestV2::Deferred => None,
                },
                completion: None,
                result: None,
                payload_retired: false,
                repairing_completed: false,
                block_hashes: Vec::new(),
                last_block: None,
            })
            .collect();
        Ok(Self {
            schema_version: RECEIVER_DATA_PLANE_SCHEMA_VERSION,
            identity: accept.identity,
            manifest_digest: offer.structural_digest,
            accept,
            accept_body_digest,
            entries,
            repairs: Vec::new(),
            sender_completion_set_digest: None,
        })
    }

    pub fn accept(&self) -> &ManifestAcceptV2 {
        &self.accept
    }

    pub fn accept_body_digest(&self) -> ContentDigestV2 {
        self.accept_body_digest
    }

    pub fn requires_authenticated_resume(&self) -> bool {
        self.sender_completion_set_digest.is_some()
            || self.entries.iter().any(|entry| {
                entry.start.is_some()
                    || entry.completion.is_some()
                    || entry.result.is_some()
                    || entry.payload_retired
                    || entry.next_plaintext_block > 0
                    || entry.plaintext_bytes > 0
            })
    }

    pub fn validate(&self, manifest: &ManifestV2) -> Result<(), ManifestV2DataError> {
        let rebuilt_offer = build_manifest_offer_v2(manifest.clone()).map_err(|error| {
            ManifestV2DataError::Codec(ManifestV2FrameCodecError::Offer(error.to_string()))
        })?;
        if self.schema_version != RECEIVER_DATA_PLANE_SCHEMA_VERSION
            || self.identity.job_id != manifest.job_id
            || self.identity.generation != manifest.generation
            || self.manifest_digest != rebuilt_offer.structural_digest
            || self.entries.len() != manifest.entries.len()
            || self.accept.identity != self.identity
            || self.accept.manifest_digest != self.manifest_digest
        {
            return Err(ManifestV2DataError::InvalidLedger(
                "identity, schema, or entry count changed".into(),
            ));
        }
        validate_accept(&rebuilt_offer, &self.accept)?;
        for (index, checkpoint) in self.entries.iter().enumerate() {
            if checkpoint.entry_id != index as u32
                || checkpoint.result.as_ref().is_some_and(|result| {
                    result.identity != self.identity || result.entry_id != checkpoint.entry_id
                })
                || checkpoint.start.is_some_and(|start| {
                    start.identity != self.identity || start.entry_id != checkpoint.entry_id
                })
                || checkpoint.completion.is_some_and(|completion| {
                    completion.identity != self.identity
                        || completion.entry_id != checkpoint.entry_id
                })
            {
                return Err(ManifestV2DataError::InvalidLedger(
                    "entry checkpoint identity changed".into(),
                ));
            }
            let entry = &manifest.entries[index];
            let block_bytes = checkpoint.block_bytes();
            if block_bytes == 0
                || block_bytes > u64::from(MAX_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES)
                || checkpoint.repairing_completed && checkpoint.content_digest.is_none()
                || matches!(entry.content_digest, EntryContentDigestV2::Known(expected) if checkpoint.content_digest != Some(expected))
                || checkpoint.next_plaintext_block > entry.plaintext_size.div_ceil(block_bytes)
                || checkpoint.plaintext_bytes
                    != checkpoint
                        .next_plaintext_block
                        .saturating_mul(block_bytes)
                        .min(entry.plaintext_size)
                || checkpoint.completion.is_some_and(|completion| {
                    completion.final_size != entry.plaintext_size
                        || (entry.kind == ManifestEntryKindV2::RegularFile
                            && Some(completion.final_digest) != checkpoint.content_digest)
                })
                || (checkpoint.arbiter == EntryArbiterV2::PayloadCompleteChosen
                    && (checkpoint.completion.is_none()
                        || checkpoint.plaintext_bytes != entry.plaintext_size))
            {
                return Err(ManifestV2DataError::InvalidLedger(
                    "inconsistent payload boundary".into(),
                ));
            }
        }
        let digest =
            canonical_manifest_v2_frame_body_digest(&ManifestV2Frame::Accept(self.accept.clone()))?;
        if digest != self.accept_body_digest {
            return Err(ManifestV2DataError::InvalidLedger(
                "Accept bytes changed after commit".into(),
            ));
        }
        Ok(())
    }

    pub fn resume_status(&self) -> ResumeStatusV2 {
        ResumeStatusV2 {
            identity: self.identity,
            accept_body_digest: self.accept_body_digest,
            plan_revision: self.accept.plan_revision,
            entries: self
                .entries
                .iter()
                .map(|checkpoint| ResumeEntryV2 {
                    entry_id: checkpoint.entry_id,
                    arbiter: checkpoint.arbiter,
                    next_plaintext_block: checkpoint.next_plaintext_block,
                    content_digest: checkpoint.content_digest,
                    entry_result: checkpoint.result.clone(),
                })
                .collect(),
            challenge_nonce: [0; 32],
            challenge_mac: [0; 32],
        }
    }

    /// Only a negotiated data reconnect may have nonempty repair maps.
    pub fn resume_frame(&self, nonce: [u8; 32], mac: [u8; 32]) -> ManifestV2Frame {
        let mut status = self.resume_status();
        status.challenge_nonce = nonce;
        status.challenge_mac = mac;
        if self.repairs.is_empty() {
            ManifestV2Frame::ResumeStatus(status)
        } else {
            ManifestV2Frame::ResumeRepair {
                status,
                bitmaps: self.repairs.clone(),
            }
        }
    }

    pub fn validate_resume_request(
        &self,
        request: &ResumeRequestV2,
    ) -> Result<(), ManifestV2DataError> {
        if request.identity != self.identity
            || request.offer.structural_digest != self.manifest_digest
            || request.accept_body_digest != self.accept_body_digest
        {
            return Err(ManifestV2DataError::AcceptMismatch);
        }
        Ok(())
    }

    pub(crate) fn has_committed_results(&self) -> bool {
        self.sender_completion_set_digest.is_some()
            && self.entries.iter().all(|entry| entry.result.is_some())
    }

    /// Keep the resumable ledger intact until replacement succeeds, even
    /// when the future is cancelled. Omit the potentially large block index.
    async fn persist_results(
        &mut self,
        store: &ReceiverDataPlaneStoreV2,
        results: &[EntryResultV2],
    ) -> Result<(), ManifestV2DataError> {
        debug_assert_eq!(results.len(), self.entries.len());
        let completed = Self {
            accept: self.accept.clone(),
            repairs: Vec::new(),
            entries: self
                .entries
                .iter()
                .zip(results)
                .map(|(entry, result)| ReceiverEntryCheckpointV2 {
                    result: Some(result.clone()),
                    block_hashes: Vec::new(),
                    last_block: None,
                    ..*entry
                })
                .collect(),
            ..*self
        };
        store.save(&completed).await?;
        *self = completed;
        Ok(())
    }

    pub fn completed_summary(&self) -> Option<ReceiverDataPlaneSummaryV2> {
        let sender_completion_set_digest = self.sender_completion_set_digest?;
        let entry_results = self
            .entries
            .iter()
            .map(|entry| entry.result.clone())
            .collect::<Option<Vec<_>>>()?;
        Some(ReceiverDataPlaneSummaryV2 {
            identity: self.identity,
            sender_completion_set_digest,
            entry_results,
        })
    }

    /// Use receiver-owned byte counts even for older non-default block sizes.
    pub(crate) fn local_progress(&self, manifest: &ManifestV2) -> Result<u64, ManifestV2DataError> {
        let staged = self.staged_payload_bytes(manifest)?;
        self.entries
            .iter()
            .zip(&manifest.entries)
            .filter(|(checkpoint, _)| checkpoint.arbiter == EntryArbiterV2::ReuseChosen)
            .try_fold(staged, |total, (_, entry)| {
                total
                    .checked_add(entry.plaintext_size)
                    .ok_or(ManifestV2DataError::ArithmeticOverflow)
            })
    }

    pub(crate) fn staged_payload_bytes(
        &self,
        manifest: &ManifestV2,
    ) -> Result<u64, ManifestV2DataError> {
        if !self.repairs.is_empty() {
            self.resume_status().validate_bitmaps(&self.repairs)?;
            validate_repair_ranges(manifest, self.accept(), &self.repairs)?;
        }
        manifest
            .entries
            .iter()
            .zip(&self.entries)
            .filter(|(_, checkpoint)| checkpoint.arbiter != EntryArbiterV2::ReuseChosen)
            .try_fold(0_u64, |total, (entry, checkpoint)| {
                let available = if checkpoint.result.is_some()
                    || checkpoint.arbiter != EntryArbiterV2::PayloadOpen
                {
                    entry.plaintext_size
                } else {
                    checkpoint
                        .plaintext_bytes
                        .checked_add(verified_suffix_bytes(
                            entry,
                            checkpoint.next_plaintext_block,
                            repair_for(&self.repairs, entry.entry_id),
                        ))
                        .filter(|&bytes| bytes <= entry.plaintext_size)
                        .ok_or(ManifestV2DataError::BlockOrder)?
                };
                total
                    .checked_add(available)
                    .ok_or(ManifestV2DataError::ArithmeticOverflow)
            })
    }

    pub(crate) fn block_index(
        &self,
        entry_id: u32,
    ) -> (&[[u8; blake3::OUT_LEN]], Option<ContentDigestV2>) {
        let entry = &self.entries[entry_id as usize];
        (
            &entry.block_hashes,
            entry.last_block.and_then(|block| block.stamp),
        )
    }

    pub(crate) fn pending_payloads(&self) -> Vec<PendingPayload> {
        self.entries
            .iter()
            .filter(|entry| {
                entry.result.is_none()
                    && entry.arbiter != EntryArbiterV2::ReuseChosen
                    && (entry.start.is_some()
                        || entry.next_plaintext_block > 0
                        || entry.completion.is_some())
                    && self.accept.entry_plans[entry.entry_id as usize].disposition
                        == EntryDispositionV2::ReceivePayload
            })
            .map(|entry| PendingPayload {
                entry_id: entry.entry_id,
                block_bytes: entry.block_bytes(),
                bytes: entry.plaintext_bytes,
                complete_digest: entry.completion.map(|completion| completion.final_digest),
            })
            .collect()
    }

    /// An accepted reuse can predate EntryStart. A late decision can also
    /// select reuse after a payload plan. Both need a live file on resume.
    pub(crate) fn pending_reuse_entries(&self) -> impl Iterator<Item = (u32, ContentDigestV2)> {
        self.entries
            .iter()
            .zip(&self.accept.entry_plans)
            .filter(|(entry, plan)| {
                entry.result.is_none()
                    && (entry.arbiter == EntryArbiterV2::ReuseChosen
                        || plan.disposition == EntryDispositionV2::ReuseExisting)
            })
            .filter_map(|(entry, _)| entry.content_digest.map(|digest| (entry.entry_id, digest)))
    }

    /// Reopen only receiver-owned payload. Keep the original start and any
    /// committed late digest so repair cannot renegotiate the file contents.
    pub(crate) fn rewind_payload(
        &mut self,
        entry_id: u32,
        next_block: u64,
        repair: Option<RepairBitmapV2>,
    ) -> Result<(), ManifestV2DataError> {
        let index = entry_id as usize;
        let checkpoint = self
            .entries
            .get_mut(index)
            .filter(|checkpoint| checkpoint.entry_id == entry_id)
            .ok_or(ManifestV2DataError::EntryOrder)?;
        if checkpoint.result.is_some()
            || checkpoint.arbiter == EntryArbiterV2::ReuseChosen
            || self.accept.entry_plans[index].disposition != EntryDispositionV2::ReceivePayload
            || next_block > checkpoint.next_plaintext_block
        {
            return Err(ManifestV2DataError::InvalidLedger(
                "invalid payload rewind".into(),
            ));
        }
        checkpoint.plaintext_bytes = next_block
            .checked_mul(checkpoint.block_bytes())
            .filter(|&bytes| bytes <= checkpoint.plaintext_bytes)
            .ok_or(ManifestV2DataError::BlockOrder)?;
        checkpoint.arbiter = EntryArbiterV2::PayloadOpen;
        checkpoint.next_plaintext_block = next_block;
        checkpoint.repairing_completed |= checkpoint.completion.is_some();
        checkpoint.completion = None;
        checkpoint.payload_retired = next_block == 0 && repair.is_none();
        let retained = if let Some(map) = repair {
            let end = map
                .last_verified()
                .and_then(|last| last.checked_add(1))
                .filter(|&end| end <= checkpoint.block_hashes.len() as u64)
                .ok_or(ManifestV2DataError::BlockOrder)?;
            self.repairs.push(map);
            end
        } else {
            next_block
        };
        checkpoint
            .block_hashes
            .truncate(usize::try_from(retained).unwrap_or(usize::MAX));
        checkpoint.last_block =
            checkpoint
                .block_hashes
                .last()
                .map(|&cv| ReceiverBlockCheckpointV2 {
                    index: checkpoint.block_hashes.len() as u64 - 1,
                    cv,
                    stamp: None,
                });
        self.sender_completion_set_digest = None;
        Ok(())
    }
}

pub(crate) struct PendingPayload {
    pub(crate) entry_id: u32,
    pub(crate) block_bytes: u64,
    pub(crate) bytes: u64,
    pub(crate) complete_digest: Option<ContentDigestV2>,
}

#[derive(Clone, Debug)]
pub struct ReceiverDataPlaneStoreV2 {
    directory: PathBuf,
}

/// A receive attempt owns the only append handle. The first line is the
/// complete V2 snapshot, followed by one changed checkpoint per line.
/// Replacing the snapshot atomically also retires all previous deltas.
struct ReceiverJournal {
    file: fs::File,
}

impl ReceiverJournal {
    async fn append(
        &mut self,
        checkpoint: &mut ReceiverEntryCheckpointV2,
    ) -> Result<(), ManifestV2DataError> {
        self.append_entries(std::slice::from_mut(checkpoint)).await
    }

    async fn append_entries(
        &mut self,
        checkpoints: &mut [ReceiverEntryCheckpointV2],
    ) -> Result<(), ManifestV2DataError> {
        // Only snapshots carry the full index. Each journal line carries one
        // idempotent update, so appending N blocks takes O(N) total bytes.
        let mut bytes = Vec::new();
        for checkpoint in checkpoints {
            let hashes = std::mem::take(&mut checkpoint.block_hashes);
            let encoded = serde_json::to_writer(&mut bytes, &*checkpoint);
            checkpoint.block_hashes = hashes;
            encoded?;
            bytes.push(b'\n');
        }
        self.file.write_all(&bytes).await?;
        self.file.flush().await?;
        self.file.sync_data().await?;
        Ok(())
    }
}

impl ReceiverDataPlaneStoreV2 {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub async fn save(
        &self,
        ledger: &ReceiverDataPlaneLedgerV2,
    ) -> Result<(), ManifestV2DataError> {
        fs::create_dir_all(&self.directory).await?;
        let final_path = self.ledger_path(ledger.identity);
        let mut bytes = serde_json::to_vec(ledger)?;
        bytes.push(b'\n');
        crate::persistence_v2::save_snapshot(final_path, &bytes).await?;
        Ok(())
    }

    async fn begin_journal(
        &self,
        ledger: &ReceiverDataPlaneLedgerV2,
    ) -> Result<ReceiverJournal, ManifestV2DataError> {
        // Compact on resume, removing any incomplete trailing write before appending.
        self.save(ledger).await?;
        let file =
            crate::local_file::open_private_append(&self.ledger_path(ledger.identity)).await?;
        Ok(ReceiverJournal { file })
    }

    pub async fn load(
        &self,
        identity: JobGenerationV2,
    ) -> Result<Option<ReceiverDataPlaneLedgerV2>, ManifestV2DataError> {
        let file = match fs::File::open(self.ledger_path(identity)).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        // Legacy snapshots consist of a single compact JSON value, including at EOF.
        reader.read_until(b'\n', &mut line).await?;
        let mut ledger: ReceiverDataPlaneLedgerV2 = serde_json::from_slice(&line)?;
        if ledger.identity != identity {
            return Err(ManifestV2DataError::IdentityMismatch);
        }
        loop {
            line.clear();
            reader.read_until(b'\n', &mut line).await?;
            // Only the last, unterminated record may be discarded after a crash.
            if !line.ends_with(b"\n") {
                break;
            }
            let mut checkpoint: ReceiverEntryCheckpointV2 = serde_json::from_slice(&line)?;
            let slot = ledger
                .entries
                .get_mut(checkpoint.entry_id as usize)
                .filter(|slot| slot.entry_id == checkpoint.entry_id && slot.result.is_none())
                .ok_or_else(|| {
                    ManifestV2DataError::InvalidLedger("invalid receiver checkpoint target".into())
                })?;
            checkpoint.block_hashes = std::mem::take(&mut slot.block_hashes);
            checkpoint.record_block(checkpoint.last_block);
            *slot = checkpoint;
        }
        Ok(Some(ledger))
    }

    fn ledger_path(&self, identity: JobGenerationV2) -> PathBuf {
        let job_id = identity
            .job_id
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        self.directory
            .join(format!("receiver-{job_id}-{}.json", identity.generation))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SenderDataPlaneSummaryV2 {
    pub identity: JobGenerationV2,
    pub accept_body_digest: ContentDigestV2,
    pub sender_completion_set_digest: ContentDigestV2,
    pub entry_results: Vec<EntryResultV2>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceiverDataPlaneSummaryV2 {
    pub identity: JobGenerationV2,
    pub sender_completion_set_digest: ContentDigestV2,
    pub entry_results: Vec<EntryResultV2>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SenderResumeIntentV2 {
    ContinueData,
    AwaitDelivery,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestV2ProgressPhase {
    Transferring,
    Verifying,
    Saving,
    WaitingForReceiverSave,
    FinalizingDelivery,
}

pub trait ManifestV2ProgressSink: Send + Sync {
    fn on_progress(&self, completed_plaintext_bytes: u64, total_plaintext_bytes: u64);
    fn on_phase(&self, phase: ManifestV2ProgressPhase);
    fn on_stage(&self, _stage: TransferStage) {}
}

#[async_trait]
pub trait ManifestV2ResultGate: Send + Sync {
    /// Completes a platform-owned save (for example SAF/MediaStore
    /// CopyAfterVerify) before result frames or delivery proof can be emitted.
    /// The gate may replace final component overrides with provider-assigned
    /// names, but cannot change entry identity, result kind, size, or digest.
    async fn commit_results(
        &self,
        manifest: &ManifestV2,
        saved_entries: &mut [SavedEntryV2],
    ) -> Result<(), ManifestV2DataError>;

    /// Reopen the local receipt for a completed job on a new connection.
    /// A replay must never publish another copy of the transferred roots.
    async fn restore_results(
        &self,
        _manifest: &ManifestV2,
        _results: &[EntryResultV2],
    ) -> Result<(), ManifestV2DataError> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopManifestV2ResultGate;

#[async_trait]
impl ManifestV2ResultGate for NoopManifestV2ResultGate {
    async fn commit_results(
        &self,
        _manifest: &ManifestV2,
        _saved_entries: &mut [SavedEntryV2],
    ) -> Result<(), ManifestV2DataError> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ManifestV2DataPlane;

impl ManifestV2DataPlane {
    /// Re-establishes a previously committed Accept without sending its raw
    /// proof capability again. ResumeRequest is the connection's first frame
    /// and carries the immutable Offer plus a fresh challenge.
    pub async fn establish_sender_reconnect<C>(
        job: &CanonicalTransferJob,
        delivery_record: &SenderDeliveryRecordV2,
        connection: &mut C,
    ) -> Result<ResumeStatusV2, ManifestV2DataError>
    where
        C: ManifestV2FrameConnection,
    {
        let (status, repairs) = Self::sender_reconnect(job, delivery_record, connection).await?;
        if !repairs.is_empty() {
            return Err(ManifestV2DataError::UnexpectedFrame(
                "waiting for contiguous resume status",
            ));
        }
        Ok(status)
    }

    async fn sender_reconnect<C: ManifestV2FrameConnection>(
        job: &CanonicalTransferJob,
        delivery_record: &SenderDeliveryRecordV2,
        connection: &mut C,
    ) -> Result<(ResumeStatusV2, Vec<RepairBitmapV2>), ManifestV2DataError> {
        let manifest = job
            .sendable_manifest()
            .ok_or(ManifestV2DataError::JobNotSealed)?;
        let offer = build_manifest_offer_v2(manifest.clone()).map_err(|error| {
            ManifestV2DataError::Codec(ManifestV2FrameCodecError::Offer(error.to_string()))
        })?;
        delivery_record
            .validate_offer(&offer)
            .map_err(ManifestV2DataError::Delivery)?;
        let accept_digest = delivery_record.accept_body_digest().ok_or_else(|| {
            ManifestV2DataError::InvalidLedger("sender Accept is not committed".into())
        })?;
        let capability = delivery_record.proof_capability().ok_or_else(|| {
            ManifestV2DataError::InvalidLedger("sender proof capability is missing".into())
        })?;
        let challenge_nonce = ManifestV2DeliveryAuthority::new_challenge_nonce()
            .map_err(ManifestV2DataError::Delivery)?;
        let request = ResumeRequestV2 {
            identity: delivery_record.identity(),
            offer: offer.clone(),
            accept_body_digest: accept_digest,
            sender_checkpoint_digest: sender_checkpoint_digest(
                offer.structural_digest,
                accept_digest,
                match delivery_record.phase() {
                    SenderTransferPhaseV2::Transferring => SenderResumeIntentV2::ContinueData,
                    SenderTransferPhaseV2::WaitingForReceiverSave
                    | SenderTransferPhaseV2::Delivered => SenderResumeIntentV2::AwaitDelivery,
                    _ => {
                        return Err(ManifestV2DataError::InvalidLedger(
                            "sender phase cannot establish a reconnect".into(),
                        ));
                    }
                },
            ),
            challenge_nonce,
        };
        connection
            .send_manifest_v2_frame(ManifestV2Frame::ResumeRequest(request))
            .await?;
        let (status, repairs) = match connection.recv_manifest_v2_frame().await? {
            ManifestV2Frame::ResumeStatus(status) => (status, Vec::new()),
            ManifestV2Frame::Error(error) => {
                return Err(destination_rejection(error, delivery_record.identity()));
            }
            ManifestV2Frame::ResumeRepair { status, bitmaps }
                if connection.supports_repair()
                    && delivery_record.phase() == SenderTransferPhaseV2::Transferring =>
            {
                status.validate_bitmaps(&bitmaps)?;
                (status, bitmaps)
            }
            _ => {
                return Err(ManifestV2DataError::UnexpectedFrame(
                    "waiting for receiver resume status",
                ));
            }
        };
        if status.challenge_nonce != challenge_nonce {
            return Err(ManifestV2DataError::AcceptMismatch);
        }
        ManifestV2DeliveryAuthority::verify_resume_challenge(
            delivery_record.identity(),
            challenge_nonce,
            status.challenge_mac,
            capability,
        )
        .map_err(ManifestV2DataError::Delivery)?;
        validate_resume_status(manifest, delivery_record, &status)?;
        let accept = delivery_record
            .accept()
            .ok_or(ManifestV2DataError::AcceptMismatch)?;
        validate_repair_ranges(manifest, accept, &repairs)?;
        Ok((status, repairs))
    }

    pub async fn send<C>(
        job: &CanonicalTransferJob,
        delivery_record: &mut SenderDeliveryRecordV2,
        delivery_store: &SenderDeliveryStoreV2,
        connection: &mut C,
        progress: &dyn ManifestV2ProgressSink,
    ) -> Result<SenderDataPlaneSummaryV2, ManifestV2DataError>
    where
        C: ManifestV2FrameConnection,
    {
        let manifest = job
            .sendable_manifest()
            .ok_or(ManifestV2DataError::JobNotSealed)?;
        let offer = build_manifest_offer_v2(manifest.clone()).map_err(|error| {
            ManifestV2DataError::Codec(ManifestV2FrameCodecError::Offer(error.to_string()))
        })?;
        prepare_sender_entry_encodings(job, delivery_record, &offer).await?;
        delivery_record
            .validate_offer(&offer)
            .map_err(ManifestV2DataError::Delivery)?;
        delivery_store
            .save(delivery_record)
            .await
            .map_err(ManifestV2DataError::Delivery)?;
        let (accept, resume_status, repairs) =
            if delivery_record.phase() == SenderTransferPhaseV2::Transferring {
                progress.on_stage(TransferStage::ManifestOffer);
                let (status, repairs) =
                    Self::sender_reconnect(job, delivery_record, connection).await?;
                let mut accept = delivery_record.accept().cloned().ok_or_else(|| {
                    ManifestV2DataError::InvalidLedger("sender Accept is missing".into())
                })?;
                for (plan, resume) in accept.entry_plans.iter_mut().zip(&status.entries) {
                    plan.next_plaintext_block = resume.next_plaintext_block;
                    if resume.arbiter == EntryArbiterV2::ReuseChosen {
                        plan.disposition = EntryDispositionV2::ReuseExisting;
                    }
                }
                (accept, Some(status), repairs)
            } else {
                progress.on_stage(TransferStage::ManifestOffer);
                connection
                    .send_manifest_v2_frame(ManifestV2Frame::Offer(offer.clone()))
                    .await?;
                let accept = match connection.recv_manifest_v2_frame().await? {
                    ManifestV2Frame::Accept(accept) => accept,
                    ManifestV2Frame::Error(error) => {
                        return Err(destination_rejection(error, delivery_record.identity()));
                    }
                    _ => return Err(ManifestV2DataError::UnexpectedFrame("waiting for Accept")),
                };
                validate_accept(&offer, &accept)?;
                (accept, None, Vec::new())
            };
        let accept_body_digest = match &resume_status {
            Some(_) => delivery_record.accept_body_digest().ok_or_else(|| {
                ManifestV2DataError::InvalidLedger("sender Accept digest is missing".into())
            })?,
            None => {
                canonical_manifest_v2_frame_body_digest(&ManifestV2Frame::Accept(accept.clone()))?
            }
        };
        let identity = accept.identity;
        if resume_status.is_none() {
            delivery_record
                .commit_accept(&accept, accept_body_digest)
                .map_err(ManifestV2DataError::Delivery)?;
            delivery_store
                .save(delivery_record)
                .await
                .map_err(ManifestV2DataError::Delivery)?;
        }
        progress.on_stage(TransferStage::ManifestAccepted);

        progress.on_phase(ManifestV2ProgressPhase::Transferring);
        let total_plaintext_bytes = manifest.totals.total_plaintext_bytes;
        let mut completed_plaintext_bytes = resume_status
            .as_ref()
            .map(|status| resume_plaintext_bytes(manifest, status, &repairs))
            .transpose()?
            .unwrap_or(0);
        progress.on_progress(completed_plaintext_bytes, total_plaintext_bytes);
        let mut completion_hasher = blake3::Hasher::new();
        let mut smart = (connection.supports_smart_blocks()
            && manifest.compression_policy == CompressionPolicyV2::Smart)
            .then(SmartCompression::new)
            .transpose()?;
        let prefix_path = delivery_store.prefix_cache_path(identity.job_id);
        let mut completions = Vec::with_capacity(manifest.entries.len());
        for entry in &manifest.entries {
            if let Some(result) = resume_status.as_ref().and_then(|status| {
                status.entries[entry.entry_id as usize]
                    .entry_result
                    .as_ref()
            }) {
                let completion = completion_from_result(entry, result)?;
                update_completion_set(&mut completion_hasher, completion)?;
                completions.push(completion);
                continue;
            }
            if let Some(checkpoint) = resume_status
                .as_ref()
                .map(|status| &status.entries[entry.entry_id as usize])
                .filter(|checkpoint| checkpoint.arbiter != EntryArbiterV2::PayloadOpen)
            {
                let completion = completion_from_resume_checkpoint(identity, entry, checkpoint)?;
                update_completion_set(&mut completion_hasher, completion)?;
                completions.push(completion);
                continue;
            }
            let plan = accept.entry_plans[entry.entry_id as usize];
            let completion = if entry.kind == ManifestEntryKindV2::Directory {
                send_directory(connection, identity, entry).await?
            } else {
                let encoding = delivery_record
                    .frozen_entry_encoding(entry.entry_id)
                    .map_err(ManifestV2DataError::Delivery)?;
                let source = job.source_for_sealed_entry(entry.entry_id)?;
                let resumed_entry_bytes = resume_status
                    .as_ref()
                    .map(|status| {
                        resume_entry_plaintext_bytes(
                            entry,
                            &status.entries[entry.entry_id as usize],
                        )
                    })
                    .transpose()?
                    .unwrap_or(0);
                send_file(
                    connection,
                    identity,
                    entry,
                    plan,
                    source,
                    encoding,
                    FileTransferProgress {
                        possible_reuse: entry.parent_entry_id.is_none()
                            && accept.root_plans[entry.root_id as usize].planned_name
                                != entry.component,
                        completed_plaintext_bytes: &mut completed_plaintext_bytes,
                        total_plaintext_bytes,
                        sink: progress,
                        resumed_entry_bytes,
                        smart: smart.as_mut(),
                        repair: repair_for(&repairs, entry.entry_id),
                        prefix_cache: Some((&prefix_path, accept_body_digest)),
                    },
                )
                .await?
            };
            update_completion_set(&mut completion_hasher, completion)?;
            completions.push(completion);
        }
        let sender_completion_set_digest =
            ContentDigestV2(*completion_hasher.finalize().as_bytes());
        progress.on_stage(TransferStage::PayloadComplete);
        connection
            .send_manifest_v2_frame(ManifestV2Frame::JobComplete(JobCompleteV2 {
                identity,
                sender_completion_set_digest,
            }))
            .await?;
        let mut entry_results = Vec::with_capacity(manifest.entries.len());
        for (entry, completion) in manifest.entries.iter().zip(completions) {
            let result = recv_entry_result(connection, identity, entry.entry_id).await?;
            validate_entry_result(entry, identity, completion, &result)?;
            entry_results.push(result);
        }
        let summary = SenderDataPlaneSummaryV2 {
            identity,
            accept_body_digest,
            sender_completion_set_digest,
            entry_results,
        };
        delivery_record
            .commit_results(&summary)
            .map_err(ManifestV2DataError::Delivery)?;
        delivery_store
            .save(delivery_record)
            .await
            .map_err(ManifestV2DataError::Delivery)?;
        if let Err(error) = fs::remove_file(prefix_path).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(%error, "sender prefix cache cleanup failed");
        }
        progress.on_phase(ManifestV2ProgressPhase::WaitingForReceiverSave);
        Ok(summary)
    }

    pub async fn receive<C, S>(
        offer: &ManifestOfferV2,
        ledger: &mut ReceiverDataPlaneLedgerV2,
        store: &ReceiverDataPlaneStoreV2,
        sink: &mut S,
        connection: &mut C,
        progress: &dyn ManifestV2ProgressSink,
        result_gate: &dyn ManifestV2ResultGate,
    ) -> Result<ReceiverDataPlaneSummaryV2, ManifestV2DataError>
    where
        C: ManifestV2FrameConnection,
        S: ManifestV2PayloadSink,
    {
        ledger.validate(&offer.manifest)?;
        let identity = ledger.identity;
        let total_plaintext_bytes = offer.manifest.totals.total_plaintext_bytes;
        if !ledger.repairs.is_empty() && !connection.supports_repair() {
            return Err(ManifestV2DataError::UnexpectedFrame(
                "repair not negotiated",
            ));
        }
        let smart_blocks = connection.supports_smart_blocks()
            && offer.manifest.compression_policy == CompressionPolicyV2::Smart;
        let mut completed_plaintext_bytes = ledger.local_progress(&offer.manifest)?;
        progress.on_phase(ManifestV2ProgressPhase::Transferring);
        progress.on_progress(completed_plaintext_bytes, total_plaintext_bytes);
        let mut journal = store.begin_journal(ledger).await?;
        let mut prefetched_start = None;
        let mut completion_hasher = blake3::Hasher::new();
        for entry in &offer.manifest.entries {
            let checkpoint_index = entry.entry_id as usize;
            if ledger.entries[checkpoint_index].result.is_some() {
                let completion = ledger.entries[checkpoint_index].completion.ok_or_else(|| {
                    ManifestV2DataError::InvalidLedger(
                        "completed entry is missing its completion fact".into(),
                    )
                })?;
                update_completion_set(&mut completion_hasher, completion)?;
                continue;
            }
            if ledger.entries[checkpoint_index].arbiter != EntryArbiterV2::PayloadOpen {
                let completion = match ledger.entries[checkpoint_index].completion {
                    Some(completion) => completion,
                    None if ledger.entries[checkpoint_index].arbiter
                        == EntryArbiterV2::ReuseChosen =>
                    {
                        EntryCompleteV2 {
                            identity,
                            entry_id: entry.entry_id,
                            final_size: entry.plaintext_size,
                            final_digest: ledger.entries[checkpoint_index].content_digest.ok_or(
                                ManifestV2DataError::InvalidLedger(
                                    "reused entry is missing its content digest".into(),
                                ),
                            )?,
                            completion_choice: EntryCompletionChoiceV2::ReuseChosen,
                        }
                    }
                    None => {
                        return Err(ManifestV2DataError::InvalidLedger(
                            "completed payload is missing its completion fact".into(),
                        ));
                    }
                };
                if ledger.entries[checkpoint_index].completion.is_none() {
                    ledger.entries[checkpoint_index].completion = Some(completion);
                    journal
                        .append(&mut ledger.entries[checkpoint_index])
                        .await?;
                }
                update_completion_set(&mut completion_hasher, completion)?;
                continue;
            }
            let plan = ledger.accept.entry_plans[checkpoint_index];
            let start = if let Some(start) = prefetched_start.take() {
                start
            } else {
                let start = recv_entry_start(connection, identity, entry.entry_id).await?;
                let checkpoint = &mut ledger.entries[checkpoint_index];
                if checkpoint.start.is_some_and(|existing| existing != start) {
                    return Err(ManifestV2DataError::DigestConflict);
                }
                checkpoint.start = Some(start);
                checkpoint.payload_retired = false;
                journal.append(checkpoint).await?;
                start
            };
            if entry.kind == ManifestEntryKindV2::Directory {
                receive_directory(
                    entry,
                    identity,
                    checkpoint_index,
                    ledger,
                    &mut journal,
                    sink,
                    connection,
                )
                .await?;
            } else {
                if plan.disposition == EntryDispositionV2::ReceivePayload {
                    sink.begin_entry(
                        entry,
                        start,
                        ledger.entries[checkpoint_index].next_plaintext_block,
                    )
                    .await?;
                }
                prefetched_start = receive_file(
                    entry,
                    plan,
                    smart_blocks,
                    checkpoint_index,
                    ledger,
                    &mut journal,
                    sink,
                    connection,
                    &mut completed_plaintext_bytes,
                    total_plaintext_bytes,
                    progress,
                )
                .await?;
            }
            let completion = ledger.entries[checkpoint_index].completion.ok_or_else(|| {
                ManifestV2DataError::InvalidLedger("entry completion missing".into())
            })?;
            update_completion_set(&mut completion_hasher, completion)?;
        }
        drop(journal);
        ledger.repairs.clear();
        let sender_digest = match connection.recv_manifest_v2_frame().await? {
            ManifestV2Frame::JobComplete(complete) if complete.identity == identity => {
                complete.sender_completion_set_digest
            }
            _ => {
                return Err(ManifestV2DataError::UnexpectedFrame(
                    "waiting for JobComplete",
                ));
            }
        };
        // File digests were checked inline. Expose one verification phase
        // for the whole job when checking the sender's completion set.
        progress.on_phase(ManifestV2ProgressPhase::Verifying);
        let expected = ContentDigestV2(*completion_hasher.finalize().as_bytes());
        if sender_digest != expected {
            return Err(ManifestV2DataError::DigestConflict);
        }
        match ledger.sender_completion_set_digest {
            Some(existing) if existing != sender_digest => {
                return Err(ManifestV2DataError::DigestConflict);
            }
            Some(_) => {}
            None => ledger.sender_completion_set_digest = Some(sender_digest),
        }
        store.save(ledger).await?;
        progress.on_stage(TransferStage::PayloadComplete);
        let entry_results = if let Some(completed) = ledger.completed_summary() {
            result_gate
                .restore_results(&offer.manifest, &completed.entry_results)
                .await?;
            completed.entry_results
        } else {
            let verified_entries = ledger
                .entries
                .iter()
                .map(|checkpoint| {
                    let completion = checkpoint.completion.ok_or_else(|| {
                        ManifestV2DataError::InvalidLedger("entry completion missing".into())
                    })?;
                    Ok(VerifiedEntryV2 {
                        entry_id: checkpoint.entry_id,
                        final_digest: (offer.manifest.entries[checkpoint.entry_id as usize].kind
                            == ManifestEntryKindV2::RegularFile)
                            .then_some(completion.final_digest),
                        completion_choice: completion.completion_choice,
                    })
                })
                .collect::<Result<Vec<_>, ManifestV2DataError>>()?;
            progress.on_phase(ManifestV2ProgressPhase::Saving);
            let mut saved_entries = sink.commit_job(&offer.manifest, &verified_entries).await?;
            result_gate
                .commit_results(&offer.manifest, &mut saved_entries)
                .await?;
            if saved_entries.len() != offer.manifest.entries.len() {
                return Err(ManifestV2DataError::DestinationContract(
                    "destination returned an incomplete result set".into(),
                ));
            }
            let mut entry_results = Vec::with_capacity(saved_entries.len());
            for (entry, (verified, saved)) in offer
                .manifest
                .entries
                .iter()
                .zip(verified_entries.iter().zip(saved_entries))
            {
                let expected_result = match verified.completion_choice {
                    EntryCompletionChoiceV2::PayloadComplete => EntryResultKindV2::Saved,
                    EntryCompletionChoiceV2::ReuseChosen => EntryResultKindV2::ReusedExisting,
                };
                if saved.entry_id != entry.entry_id || saved.result != expected_result {
                    return Err(ManifestV2DataError::DestinationContract(
                        "destination result set is noncanonical".into(),
                    ));
                }
                let result = EntryResultV2 {
                    identity,
                    entry_id: entry.entry_id,
                    result: saved.result,
                    final_size: entry.plaintext_size,
                    final_digest: verified.final_digest,
                    final_component_override: saved.final_component_override,
                };
                entry_results.push(result);
            }
            ledger.persist_results(store, &entry_results).await?;
            entry_results
        };
        sink.results_persisted(&entry_results).await;
        for result in &entry_results {
            connection
                .send_manifest_v2_frame(ManifestV2Frame::EntryResult(result.clone()))
                .await?;
        }
        progress.on_phase(ManifestV2ProgressPhase::FinalizingDelivery);
        Ok(ReceiverDataPlaneSummaryV2 {
            identity,
            sender_completion_set_digest: sender_digest,
            entry_results,
        })
    }
}

async fn send_directory<C>(
    connection: &mut C,
    identity: JobGenerationV2,
    entry: &ManifestEntryV2,
) -> Result<EntryCompleteV2, ManifestV2DataError>
where
    C: ManifestV2FrameConnection,
{
    connection
        .send_manifest_v2_frame(ManifestV2Frame::EntryStart(EntryStartV2 {
            identity,
            entry_id: entry.entry_id,
            encoding: EntryEncodingV2::Identity,
            plaintext_block_bytes: DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES,
        }))
        .await?;
    let completion = EntryCompleteV2 {
        identity,
        entry_id: entry.entry_id,
        final_size: 0,
        final_digest: empty_digest(),
        completion_choice: EntryCompletionChoiceV2::PayloadComplete,
    };
    connection
        .send_manifest_v2_frame(ManifestV2Frame::EntryComplete(completion))
        .await?;
    Ok(completion)
}

struct FileTransferProgress<'a> {
    possible_reuse: bool,
    completed_plaintext_bytes: &'a mut u64,
    total_plaintext_bytes: u64,
    sink: &'a dyn ManifestV2ProgressSink,
    resumed_entry_bytes: u64,
    repair: Option<&'a RepairBitmapV2>,
    prefix_cache: Option<(&'a Path, ContentDigestV2)>,
    smart: Option<&'a mut SmartCompression>,
}

async fn send_file<C>(
    connection: &mut C,
    identity: JobGenerationV2,
    entry: &ManifestEntryV2,
    plan: envoix_protocol::manifest_v2_frames::EntryPlanV2,
    source: PreparedFileSource,
    encoding: EntryEncodingV2,
    progress: FileTransferProgress<'_>,
) -> Result<EntryCompleteV2, ManifestV2DataError>
where
    C: ManifestV2FrameConnection,
{
    let block_bytes = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES;
    connection
        .send_manifest_v2_frame(ManifestV2Frame::EntryStart(EntryStartV2 {
            identity,
            entry_id: entry.entry_id,
            encoding,
            plaintext_block_bytes: block_bytes,
        }))
        .await?;
    let known_digest = match entry.content_digest {
        EntryContentDigestV2::Known(digest) => Some(digest),
        EntryContentDigestV2::Deferred => None,
    };
    if plan.disposition == EntryDispositionV2::ReuseExisting {
        let digest = known_digest.ok_or(ManifestV2DataError::ReuseUnavailable)?;
        source.verify_unchanged().await?;
        let completion = EntryCompleteV2 {
            identity,
            entry_id: entry.entry_id,
            final_size: entry.plaintext_size,
            final_digest: digest,
            completion_choice: EntryCompletionChoiceV2::ReuseChosen,
        };
        connection
            .send_manifest_v2_frame(ManifestV2Frame::EntryComplete(completion))
            .await?;
        *progress.completed_plaintext_bytes = progress
            .completed_plaintext_bytes
            .checked_add(
                entry
                    .plaintext_size
                    .saturating_sub(progress.resumed_entry_bytes),
            )
            .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
        progress.sink.on_progress(
            *progress.completed_plaintext_bytes,
            progress.total_plaintext_bytes,
        );
        return Ok(completion);
    }

    let (mut file, metadata) = source.open_with_metadata().await?;
    // Always retain the final block for the BLAKE3 root operation, even
    // when the receiver committed every block before losing the connection.
    let non_final = entry.plaintext_size.saturating_sub(1) / u64::from(block_bytes);
    let mut prefix = sender_prefix::Prefix::empty();
    if non_final > 0
        && let Some((path, accept)) = progress.prefix_cache
        && let Some(key) = sender_prefix::source_key(accept, entry.entry_id, &metadata)
    {
        let repair_end = progress
            .repair
            .and_then(RepairBitmapV2::last_verified)
            .map_or(0, |last| last.saturating_add(1).min(non_final));
        prefix = sender_prefix::Prefix::restore(
            path,
            key,
            plan.next_plaintext_block.min(non_final),
            repair_end,
        )
        .await;
    }
    if prefix.offset() != 0 {
        file.seek(std::io::SeekFrom::Start(prefix.offset())).await?;
    }
    let mut smart = progress.smart;
    let mut preference = encoding;
    let mut reuse_chosen = false;
    // Keep-both reserves the original name only when it is free. A changed
    // root name hints at a collision, never authorizes reuse on its own.
    let final_digest = loop {
        if let Some(map) = progress.repair
            && let Some(offset) = prefix.skip_verified(map).await
        {
            file.seek(std::io::SeekFrom::Start(offset)).await?;
        }
        let plaintext_offset = prefix.offset();
        let block_index = plaintext_offset / u64::from(block_bytes);
        let remaining = entry.plaintext_size - plaintext_offset;
        let length = remaining.min(block_bytes as u64) as usize;
        let mut bytes = vec![0_u8; length];
        file.read_exact(&mut bytes).await?;
        #[cfg(test)]
        source
            .bytes_read
            .fetch_add(length as u64, std::sync::atomic::Ordering::Relaxed);
        let last = remaining == length as u64;
        let digest = if last {
            let digest = ContentDigestV2(*prefix.finish(&bytes).as_bytes());
            if known_digest.is_some_and(|expected| expected != digest)
                || source
                    .expected_digest
                    .is_some_and(|expected| expected != digest)
            {
                return Err(ManifestV2DataError::FinalMismatch);
            }
            if known_digest.is_none() {
                source.verify_unchanged().await?;
                if progress.possible_reuse {
                    reuse_chosen = send_late_digest_and_receive_status(
                        connection,
                        identity,
                        entry.entry_id,
                        digest,
                    )
                    .await?;
                }
            }
            Some(digest)
        } else {
            prefix.push(&bytes).await;
            None
        };
        if length > 0
            && block_index >= plan.next_plaintext_block
            && !progress.repair.is_some_and(|map| map.contains(block_index))
        {
            if !reuse_chosen {
                let encoded_bytes = match smart.as_deref_mut() {
                    Some(model) => model.encode(&mut preference, bytes)?,
                    None => encode_block(encoding, bytes)?,
                };
                let encoded_len = encoded_bytes.len();
                let started = smart.as_ref().map(|_| std::time::Instant::now());
                let response = connection
                    .send_entry_block_or_recv_frame(EntryBlockV2 {
                        identity,
                        entry_id: entry.entry_id,
                        block_index,
                        plaintext_offset,
                        plaintext_length: length as u32,
                        encoded_bytes,
                    })
                    .await?;
                if let Some((model, start)) = smart.as_deref_mut().zip(started) {
                    model.record_write(encoded_len, start.elapsed());
                }
                if let Some(frame) = response {
                    handle_sender_control(frame, identity)?;
                }
                progress.sink.on_stage(TransferStage::FirstPayload);
            }
            *progress.completed_plaintext_bytes = progress
                .completed_plaintext_bytes
                .checked_add(length as u64)
                .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
            progress.sink.on_progress(
                *progress.completed_plaintext_bytes,
                progress.total_plaintext_bytes,
            );
        }
        if let Some(digest) = digest {
            break digest;
        }
    };
    source.verify_unchanged().await?;
    let completion = EntryCompleteV2 {
        identity,
        entry_id: entry.entry_id,
        final_size: entry.plaintext_size,
        final_digest,
        completion_choice: if reuse_chosen {
            EntryCompletionChoiceV2::ReuseChosen
        } else {
            EntryCompletionChoiceV2::PayloadComplete
        },
    };
    connection
        .send_manifest_v2_frame(ManifestV2Frame::EntryComplete(completion))
        .await?;
    Ok(completion)
}

async fn send_late_digest_and_receive_status<C>(
    connection: &mut C,
    identity: JobGenerationV2,
    entry_id: u32,
    digest: ContentDigestV2,
) -> Result<bool, ManifestV2DataError>
where
    C: ManifestV2FrameConnection,
{
    connection
        .send_manifest_v2_frame(ManifestV2Frame::EntryContentDigest(
            EntryContentDigestFrameV2 {
                identity,
                entry_id,
                digest,
                decision: EntryDigestDecisionV2::Proposed,
            },
        ))
        .await?;
    let response = match connection.recv_manifest_v2_frame().await? {
        ManifestV2Frame::EntryContentDigest(response) => response,
        frame => {
            handle_sender_control(frame, identity)?;
            return Err(ManifestV2DataError::UnexpectedFrame(
                "waiting for late-digest decision",
            ));
        }
    };
    if response.identity != identity
        || response.entry_id != entry_id
        || response.digest != digest
        || response.decision == EntryDigestDecisionV2::Proposed
    {
        return Err(ManifestV2DataError::IdentityMismatch);
    }
    Ok(response.decision == EntryDigestDecisionV2::ReuseExisting)
}

async fn recv_entry_start<C>(
    connection: &mut C,
    identity: JobGenerationV2,
    entry_id: u32,
) -> Result<EntryStartV2, ManifestV2DataError>
where
    C: ManifestV2FrameConnection,
{
    match connection.recv_manifest_v2_frame().await? {
        ManifestV2Frame::EntryStart(start)
            if start.identity == identity && start.entry_id == entry_id =>
        {
            Ok(start)
        }
        _ => Err(ManifestV2DataError::UnexpectedFrame(
            "waiting for EntryStart",
        )),
    }
}

async fn receive_directory<C, S>(
    entry: &ManifestEntryV2,
    identity: JobGenerationV2,
    checkpoint_index: usize,
    ledger: &mut ReceiverDataPlaneLedgerV2,
    journal: &mut ReceiverJournal,
    sink: &mut S,
    connection: &mut C,
) -> Result<(), ManifestV2DataError>
where
    C: ManifestV2FrameConnection,
    S: ManifestV2PayloadSink,
{
    let completion = match connection.recv_manifest_v2_frame().await? {
        ManifestV2Frame::EntryComplete(completion) => completion,
        _ => {
            return Err(ManifestV2DataError::UnexpectedFrame(
                "waiting for directory completion",
            ));
        }
    };
    if completion.identity != identity
        || completion.entry_id != entry.entry_id
        || completion.final_size != 0
        || completion.final_digest != empty_digest()
        || completion.completion_choice != EntryCompletionChoiceV2::PayloadComplete
    {
        return Err(ManifestV2DataError::FinalMismatch);
    }
    sink.stage_directory(entry).await?;
    let checkpoint = &mut ledger.entries[checkpoint_index];
    checkpoint.arbiter = EntryArbiterV2::PayloadCompleteChosen;
    checkpoint.completion = Some(completion);
    journal
        .append(&mut ledger.entries[checkpoint_index])
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn receive_file<C, S>(
    entry: &ManifestEntryV2,
    plan: envoix_protocol::manifest_v2_frames::EntryPlanV2,
    smart_blocks: bool,
    checkpoint_index: usize,
    ledger: &mut ReceiverDataPlaneLedgerV2,
    journal: &mut ReceiverJournal,
    sink: &mut S,
    connection: &mut C,
    completed_plaintext_bytes: &mut u64,
    total_plaintext_bytes: u64,
    progress: &dyn ManifestV2ProgressSink,
) -> Result<Option<EntryStartV2>, ManifestV2DataError>
where
    C: ManifestV2FrameConnection,
    S: ManifestV2PayloadSink,
{
    let identity = ledger.identity;
    let resumed_as_reuse = ledger.entries[checkpoint_index].arbiter == EntryArbiterV2::ReuseChosen;
    if plan.disposition == EntryDispositionV2::ReuseExisting {
        let digest = ledger.entries[checkpoint_index]
            .content_digest
            .ok_or(ManifestV2DataError::ReuseUnavailable)?;
        if !sink.try_choose_reuse(entry, digest).await? {
            return Err(ManifestV2DataError::ReuseUnavailable);
        }
        ledger.entries[checkpoint_index].arbiter = EntryArbiterV2::ReuseChosen;
        journal
            .append(&mut ledger.entries[checkpoint_index])
            .await?;
        if !resumed_as_reuse {
            *completed_plaintext_bytes = completed_plaintext_bytes
                .checked_add(entry.plaintext_size)
                .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
            progress.on_progress(*completed_plaintext_bytes, total_plaintext_bytes);
        }
    }

    let report_block = |total: &mut u64, bytes: u32| -> Result<(), ManifestV2DataError> {
        *total = total
            .checked_add(u64::from(bytes))
            .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
        progress.on_stage(TransferStage::FirstPayload);
        progress.on_progress(*total, total_plaintext_bytes);
        Ok(())
    };
    let mut frame = connection.recv_manifest_v2_frame().await?;
    let (completion, pending_bytes) = loop {
        frame = match frame {
            ManifestV2Frame::EntryContentDigest(digest_frame) => {
                if digest_frame.identity != identity || digest_frame.entry_id != entry.entry_id {
                    return Err(ManifestV2DataError::IdentityMismatch);
                }
                if digest_frame.decision != EntryDigestDecisionV2::Proposed {
                    return Err(ManifestV2DataError::UnexpectedFrame(
                        "receiver expected a proposed content digest",
                    ));
                }
                let checkpoint = &mut ledger.entries[checkpoint_index];
                // A committed response survives retransmission and reconnect,
                // even when another matching file has appeared in the meantime.
                if let Some(existing) = checkpoint.content_digest {
                    if existing != digest_frame.digest {
                        retire_mismatch(entry, checkpoint_index, ledger, journal, sink).await?;
                        return Err(ManifestV2DataError::DigestConflict);
                    }
                } else {
                    if checkpoint.arbiter == EntryArbiterV2::PayloadOpen
                        && !checkpoint.repairing_completed
                        && sink.try_choose_reuse(entry, digest_frame.digest).await?
                    {
                        let received_plaintext = checkpoint
                            .plaintext_bytes
                            .checked_add(verified_suffix_bytes(
                                entry,
                                checkpoint.next_plaintext_block,
                                repair_for(&ledger.repairs, entry.entry_id),
                            ))
                            .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
                        checkpoint.arbiter = EntryArbiterV2::ReuseChosen;
                        checkpoint.next_plaintext_block = 0;
                        checkpoint.plaintext_bytes = 0;
                        checkpoint.record_block(None);
                        *completed_plaintext_bytes = completed_plaintext_bytes
                            .checked_add(entry.plaintext_size.saturating_sub(received_plaintext))
                            .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
                        progress.on_progress(*completed_plaintext_bytes, total_plaintext_bytes);
                    }
                    checkpoint.content_digest = Some(digest_frame.digest);
                    journal.append(checkpoint).await?;
                }
                let decision =
                    if ledger.entries[checkpoint_index].arbiter == EntryArbiterV2::ReuseChosen {
                        EntryDigestDecisionV2::ReuseExisting
                    } else {
                        EntryDigestDecisionV2::ContinuePayload
                    };
                connection
                    .send_manifest_v2_frame(ManifestV2Frame::EntryContentDigest(
                        EntryContentDigestFrameV2 {
                            identity,
                            entry_id: entry.entry_id,
                            digest: digest_frame.digest,
                            decision,
                        },
                    ))
                    .await?;
                connection.recv_manifest_v2_frame().await?
            }
            ManifestV2Frame::EntryBlock(block) => {
                let encoding = validate_block(
                    entry,
                    &ledger.entries[checkpoint_index],
                    &block,
                    smart_blocks,
                )?;
                if ledger.entries[checkpoint_index].arbiter != EntryArbiterV2::PayloadOpen {
                    return Err(ManifestV2DataError::BlockOrder);
                }
                let block = decode_block(encoding, block)?;
                let block_length = block.plaintext_length;
                let mut following = connection.recv_manifest_v2_frame();
                let early = if u64::from(block_length) == entry.plaintext_size {
                    // Race the next frame against the only payload write. If
                    // disk wins, keep the partial read alive while we commit
                    // the block, then finish that same read.
                    let mut write = sink.write_block(entry, &block);
                    tokio::select! {
                        biased;
                        received = &mut following => {
                            write.await?;
                            Some(received)
                        }
                        written = &mut write => {
                            written?;
                            None
                        }
                    }
                } else {
                    sink.write_block(entry, &block).await?;
                    None
                };
                drop(block);
                let checkpoint = &mut ledger.entries[checkpoint_index];
                checkpoint.record_block(sink.block_checkpoint(entry.entry_id));
                checkpoint.next_plaintext_block = checkpoint
                    .next_plaintext_block
                    .checked_add(1)
                    .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
                if let Some(map) = repair_for(&ledger.repairs, entry.entry_id) {
                    while map.contains(checkpoint.next_plaintext_block) {
                        checkpoint.next_plaintext_block += 1;
                    }
                }
                checkpoint.plaintext_bytes = checkpoint
                    .next_plaintext_block
                    .saturating_mul(checkpoint.block_bytes())
                    .min(entry.plaintext_size);
                if let Some(Ok(ManifestV2Frame::EntryComplete(done))) = &early
                    && done.identity == identity
                    && done.entry_id == entry.entry_id
                    && done.final_size == entry.plaintext_size
                    && done.completion_choice == EntryCompletionChoiceV2::PayloadComplete
                {
                    // Completion persists the full checkpoint after verification.
                    // Credit these bytes only once that record is durable.
                    break (*done, block_length);
                }
                journal.append(checkpoint).await?;
                report_block(completed_plaintext_bytes, block_length)?;
                match early {
                    Some(received) => received?,
                    None => following.await?,
                }
            }
            ManifestV2Frame::EntryComplete(completion) => break (completion, 0),
            ManifestV2Frame::Cancel(cancel) if cancel.identity == identity => {
                return Err(ManifestV2DataError::UnexpectedFrame("peer canceled entry"));
            }
            ManifestV2Frame::Error(error) if error.identity == identity => {
                return Err(ManifestV2DataError::UnexpectedFrame(
                    "peer reported failure",
                ));
            }
            _ => {
                return Err(ManifestV2DataError::UnexpectedFrame(
                    "receiving entry payload",
                ));
            }
        };
    };
    if completion.identity != identity || completion.entry_id != entry.entry_id {
        return Err(ManifestV2DataError::IdentityMismatch);
    }
    if ledger.entries[checkpoint_index]
        .content_digest
        .is_some_and(|digest| digest != completion.final_digest)
    {
        retire_mismatch(entry, checkpoint_index, ledger, journal, sink).await?;
        return Err(ManifestV2DataError::DigestConflict);
    }
    if completion.final_size != entry.plaintext_size {
        retire_mismatch(entry, checkpoint_index, ledger, journal, sink).await?;
        return Err(ManifestV2DataError::FinalMismatch);
    }
    ledger.entries[checkpoint_index].completion = Some(completion);
    receive_file_completion(
        entry,
        checkpoint_index,
        ledger,
        journal,
        sink,
        completion.final_digest,
    )
    .await?;
    if pending_bytes > 0
        && ledger
            .entries
            .get(checkpoint_index + 1)
            .is_some_and(|next| {
                next.start.is_none()
                    && next.result.is_none()
                    && next.arbiter == EntryArbiterV2::PayloadOpen
                    && !next.payload_retired
            })
    {
        return commit_before_next_entry(connection, ledger, checkpoint_index, journal, || {
            report_block(completed_plaintext_bytes, pending_bytes)
        })
        .await
        .map(Some);
    }
    journal
        .append(&mut ledger.entries[checkpoint_index])
        .await?;
    if pending_bytes > 0 {
        report_block(completed_plaintext_bytes, pending_bytes)?;
    }
    Ok(None)
}

// A fresh next entry can share the last file's sync. Each line still replays
// independently, and no payload starts until its own start is durable.
async fn commit_before_next_entry<C: ManifestV2FrameConnection>(
    connection: &mut C,
    ledger: &mut ReceiverDataPlaneLedgerV2,
    index: usize,
    journal: &mut ReceiverJournal,
    report: impl FnOnce() -> Result<(), ManifestV2DataError>,
) -> Result<EntryStartV2, ManifestV2DataError> {
    let next = index + 1;
    let mut read = std::pin::pin!(recv_entry_start(
        connection,
        ledger.identity,
        ledger.entries[next].entry_id,
    ));
    // Poll once without waiting for the peer. Keep a partial read alive.
    let ready = tokio::select! {
        biased;
        start = &mut read => Some(start),
        _ = std::future::ready(()) => None,
    };
    let end = if let Some(Ok(start)) = ready {
        ledger.entries[next].start = Some(start);
        next
    } else {
        index
    };
    journal
        .append_entries(&mut ledger.entries[index..=end])
        .await?;
    report()?;
    match ready {
        Some(start) => start,
        None => {
            let start = read.await?;
            ledger.entries[next].start = Some(start);
            journal.append(&mut ledger.entries[next]).await?;
            Ok(start)
        }
    }
}

async fn receive_file_completion<S>(
    entry: &ManifestEntryV2,
    checkpoint_index: usize,
    ledger: &mut ReceiverDataPlaneLedgerV2,
    journal: &mut ReceiverJournal,
    sink: &mut S,
    final_digest: ContentDigestV2,
) -> Result<(), ManifestV2DataError>
where
    S: ManifestV2PayloadSink,
{
    let completion = ledger.entries[checkpoint_index]
        .completion
        .ok_or_else(|| ManifestV2DataError::InvalidLedger("completion was not committed".into()))?;
    match completion.completion_choice {
        EntryCompletionChoiceV2::ReuseChosen => {
            if ledger.entries[checkpoint_index].arbiter != EntryArbiterV2::ReuseChosen {
                return Err(ManifestV2DataError::ReuseUnavailable);
            }
        }
        EntryCompletionChoiceV2::PayloadComplete => {
            if ledger.entries[checkpoint_index].arbiter != EntryArbiterV2::PayloadOpen
                || ledger.entries[checkpoint_index].plaintext_bytes != entry.plaintext_size
            {
                retire_mismatch(entry, checkpoint_index, ledger, journal, sink).await?;
                return Err(ManifestV2DataError::FinalMismatch);
            }
            if let Err(error) = sink.verify_payload(entry, final_digest).await {
                retire_mismatch(entry, checkpoint_index, ledger, journal, sink).await?;
                return Err(error);
            }
            ledger.entries[checkpoint_index].arbiter = EntryArbiterV2::PayloadCompleteChosen;
        }
    }
    // A completion-only digest becomes durable only after successful verification.
    ledger.entries[checkpoint_index].content_digest = Some(final_digest);
    Ok(())
}

async fn retire_mismatch<S>(
    entry: &ManifestEntryV2,
    checkpoint_index: usize,
    ledger: &mut ReceiverDataPlaneLedgerV2,
    journal: &mut ReceiverJournal,
    sink: &mut S,
) -> Result<(), ManifestV2DataError>
where
    S: ManifestV2PayloadSink,
{
    let checkpoint = &mut ledger.entries[checkpoint_index];
    checkpoint.payload_retired = true;
    checkpoint.record_block(None);
    checkpoint.arbiter = EntryArbiterV2::PayloadOpen;
    checkpoint.next_plaintext_block = 0;
    checkpoint.plaintext_bytes = 0;
    // Retiring bytes must never undo a previously committed content identity.
    checkpoint.completion = None;
    journal
        .append(&mut ledger.entries[checkpoint_index])
        .await?;
    sink.retire_payload(entry).await?;
    Ok(())
}

fn destination_rejection(
    error: envoix_protocol::manifest_v2_frames::ManifestErrorV2,
    identity: JobGenerationV2,
) -> ManifestV2DataError {
    match error.destination_cause(identity) {
        Some(cause) => CoreError::PeerCause(cause).into(),
        None => ManifestV2DataError::UnexpectedFrame("invalid destination rejection"),
    }
}

pub(super) fn validate_accept(
    offer: &ManifestOfferV2,
    accept: &ManifestAcceptV2,
) -> Result<(), ManifestV2DataError> {
    if accept.identity.job_id != offer.manifest.job_id
        || accept.identity.generation != offer.manifest.generation
        || accept.manifest_digest != offer.structural_digest
        || accept.root_plans.len() != offer.manifest.roots.len()
        || accept.entry_plans.len() != offer.manifest.entries.len()
    {
        return Err(ManifestV2DataError::AcceptMismatch);
    }
    for (index, (root, plan)) in offer
        .manifest
        .roots
        .iter()
        .zip(&accept.root_plans)
        .enumerate()
    {
        if root.root_id != index as u32 || plan.root_id != root.root_id {
            return Err(ManifestV2DataError::AcceptMismatch);
        }
    }
    for (entry, plan) in offer.manifest.entries.iter().zip(&accept.entry_plans) {
        if plan.entry_id != entry.entry_id
            || entry.kind == ManifestEntryKindV2::Directory
                && (plan.disposition != EntryDispositionV2::ReceivePayload
                    || plan.next_plaintext_block != 0)
            || plan.disposition == EntryDispositionV2::ReuseExisting
                && (!matches!(entry.content_digest, EntryContentDigestV2::Known(_))
                    || plan.next_plaintext_block != 0)
        {
            return Err(ManifestV2DataError::AcceptMismatch);
        }
        let block_bytes = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64;
        let total_blocks = entry
            .plaintext_size
            .checked_add(block_bytes - 1)
            .ok_or(ManifestV2DataError::ArithmeticOverflow)?
            / block_bytes;
        if plan.next_plaintext_block > total_blocks {
            return Err(ManifestV2DataError::AcceptMismatch);
        }
    }
    Ok(())
}

fn validate_resume_status(
    manifest: &ManifestV2,
    record: &SenderDeliveryRecordV2,
    status: &ResumeStatusV2,
) -> Result<(), ManifestV2DataError> {
    let accept = record.accept().ok_or_else(|| {
        ManifestV2DataError::InvalidLedger("sender Accept is missing during resume".into())
    })?;
    if status.identity != record.identity()
        || Some(status.accept_body_digest) != record.accept_body_digest()
        || status.plan_revision != accept.plan_revision
        || status.entries.len() != manifest.entries.len()
    {
        return Err(ManifestV2DataError::AcceptMismatch);
    }
    for (entry, checkpoint) in manifest.entries.iter().zip(&status.entries) {
        let total_blocks = entry
            .plaintext_size
            .checked_add(DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64 - 1)
            .ok_or(ManifestV2DataError::ArithmeticOverflow)?
            / DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64;
        let result_matches_arbiter = checkpoint.entry_result.as_ref().is_none_or(|result| {
            matches!(
                (checkpoint.arbiter, result.result),
                (
                    EntryArbiterV2::ReuseChosen,
                    EntryResultKindV2::ReusedExisting
                ) | (
                    EntryArbiterV2::PayloadCompleteChosen,
                    EntryResultKindV2::Saved
                )
            )
        });
        let arbiter_shape_valid = match checkpoint.arbiter {
            EntryArbiterV2::PayloadOpen => checkpoint.entry_result.is_none(),
            EntryArbiterV2::ReuseChosen => {
                entry.kind == ManifestEntryKindV2::RegularFile
                    && checkpoint.next_plaintext_block == 0
                    && checkpoint.content_digest.is_some()
            }
            EntryArbiterV2::PayloadCompleteChosen => true,
        };
        if checkpoint.entry_id != entry.entry_id
            || checkpoint.next_plaintext_block > total_blocks
            || !arbiter_shape_valid
            || !result_matches_arbiter
            || checkpoint.entry_result.as_ref().is_some_and(|result| {
                result.identity != status.identity
                    || result.entry_id != entry.entry_id
                    || completion_from_result(entry, result).is_err()
            })
        {
            return Err(ManifestV2DataError::InvalidLedger(
                "receiver resume boundary is inconsistent".into(),
            ));
        }
    }
    if matches!(
        record.phase(),
        SenderTransferPhaseV2::WaitingForReceiverSave | SenderTransferPhaseV2::Delivered
    ) {
        let completed = record.completed_data_summary().ok_or_else(|| {
            ManifestV2DataError::InvalidLedger(
                "sender waiting-for-save record has no completed result set".into(),
            )
        })?;
        if status
            .entries
            .iter()
            .map(|entry| entry.entry_result.clone())
            .collect::<Option<Vec<_>>>()
            .as_deref()
            != Some(completed.entry_results.as_slice())
        {
            return Err(ManifestV2DataError::InvalidLedger(
                "receiver resume result set differs from the sender checkpoint".into(),
            ));
        }
    }
    Ok(())
}

fn validate_repair_ranges(
    manifest: &ManifestV2,
    accept: &ManifestAcceptV2,
    repairs: &[RepairBitmapV2],
) -> Result<(), ManifestV2DataError> {
    for map in repairs {
        let index = map.entry_id as usize;
        let entry = manifest
            .entries
            .get(index)
            .ok_or(ManifestV2DataError::EntryOrder)?;
        let blocks = entry.plaintext_size.div_ceil(crate::block_tree::BLOCK);
        if entry.kind != ManifestEntryKindV2::RegularFile
            || accept
                .entry_plans
                .get(index)
                .is_none_or(|plan| plan.disposition != EntryDispositionV2::ReceivePayload)
            || map.last_verified().is_none_or(|last| last >= blocks)
        {
            return Err(ManifestV2DataError::BlockOrder);
        }
    }
    Ok(())
}

fn repair_for(repairs: &[RepairBitmapV2], entry_id: u32) -> Option<&RepairBitmapV2> {
    repairs
        .binary_search_by_key(&entry_id, |map| map.entry_id)
        .ok()
        .map(|index| &repairs[index])
}

// The contiguous boundary moves across previously credited blocks. Only count
// verified bytes beyond it, including the exact length of a short final block.
fn verified_suffix_bytes(entry: &ManifestEntryV2, from: u64, map: Option<&RepairBitmapV2>) -> u64 {
    let Some(map) = map else {
        return 0;
    };
    let Some(last) = map.last_verified() else {
        return 0;
    };
    let block = crate::block_tree::BLOCK;
    (from.max(map.first_block)..=last)
        .filter(|&index| map.contains(index))
        .map(|index| (entry.plaintext_size - index * block).min(block))
        .sum()
}

fn resume_plaintext_bytes(
    manifest: &ManifestV2,
    status: &ResumeStatusV2,
    repairs: &[RepairBitmapV2],
) -> Result<u64, ManifestV2DataError> {
    manifest
        .entries
        .iter()
        .zip(&status.entries)
        .try_fold(0_u64, |total, (entry, checkpoint)| {
            total
                .checked_add(resume_entry_plaintext_bytes(entry, checkpoint)?)
                .and_then(|bytes| {
                    bytes.checked_add(verified_suffix_bytes(
                        entry,
                        checkpoint.next_plaintext_block,
                        repair_for(repairs, entry.entry_id),
                    ))
                })
                .ok_or(ManifestV2DataError::ArithmeticOverflow)
        })
}

fn resume_entry_plaintext_bytes(
    entry: &ManifestEntryV2,
    checkpoint: &ResumeEntryV2,
) -> Result<u64, ManifestV2DataError> {
    if checkpoint.entry_id != entry.entry_id {
        return Err(ManifestV2DataError::EntryOrder);
    }
    if checkpoint.entry_result.is_some()
        || matches!(
            checkpoint.arbiter,
            EntryArbiterV2::ReuseChosen | EntryArbiterV2::PayloadCompleteChosen
        )
    {
        return Ok(entry.plaintext_size);
    }
    checkpoint
        .next_plaintext_block
        .checked_mul(DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64)
        .map(|bytes| bytes.min(entry.plaintext_size))
        .ok_or(ManifestV2DataError::ArithmeticOverflow)
}

fn completion_from_result(
    entry: &ManifestEntryV2,
    result: &EntryResultV2,
) -> Result<EntryCompleteV2, ManifestV2DataError> {
    if result.entry_id != entry.entry_id || result.final_size != entry.plaintext_size {
        return Err(ManifestV2DataError::FinalMismatch);
    }
    let final_digest = match entry.kind {
        ManifestEntryKindV2::RegularFile => result
            .final_digest
            .ok_or(ManifestV2DataError::FinalMismatch)?,
        ManifestEntryKindV2::Directory if result.final_digest.is_none() => empty_digest(),
        ManifestEntryKindV2::Directory => return Err(ManifestV2DataError::FinalMismatch),
    };
    Ok(EntryCompleteV2 {
        identity: result.identity,
        entry_id: result.entry_id,
        final_size: result.final_size,
        final_digest,
        completion_choice: match result.result {
            EntryResultKindV2::Saved => EntryCompletionChoiceV2::PayloadComplete,
            EntryResultKindV2::ReusedExisting => EntryCompletionChoiceV2::ReuseChosen,
        },
    })
}

fn completion_from_resume_checkpoint(
    identity: JobGenerationV2,
    entry: &ManifestEntryV2,
    checkpoint: &ResumeEntryV2,
) -> Result<EntryCompleteV2, ManifestV2DataError> {
    let (final_digest, completion_choice) = match checkpoint.arbiter {
        EntryArbiterV2::PayloadOpen => {
            return Err(ManifestV2DataError::InvalidLedger(
                "open payload cannot be treated as complete".into(),
            ));
        }
        EntryArbiterV2::ReuseChosen => (
            checkpoint.content_digest.ok_or_else(|| {
                ManifestV2DataError::InvalidLedger(
                    "reused entry is missing its content digest".into(),
                )
            })?,
            EntryCompletionChoiceV2::ReuseChosen,
        ),
        EntryArbiterV2::PayloadCompleteChosen => (
            if entry.kind == ManifestEntryKindV2::Directory {
                empty_digest()
            } else {
                checkpoint.content_digest.ok_or_else(|| {
                    ManifestV2DataError::InvalidLedger(
                        "completed file is missing its content digest".into(),
                    )
                })?
            },
            EntryCompletionChoiceV2::PayloadComplete,
        ),
    };
    Ok(EntryCompleteV2 {
        identity,
        entry_id: entry.entry_id,
        final_size: entry.plaintext_size,
        final_digest,
        completion_choice,
    })
}

fn sender_checkpoint_digest(
    manifest_digest: ContentDigestV2,
    accept_body_digest: ContentDigestV2,
    intent: SenderResumeIntentV2,
) -> ContentDigestV2 {
    let mut hasher = blake3::Hasher::new_derive_key("envoix/manifest/v2/sender-checkpoint");
    hasher.update(&manifest_digest.0);
    hasher.update(&accept_body_digest.0);
    hasher.update(&[match intent {
        SenderResumeIntentV2::ContinueData => 1,
        SenderResumeIntentV2::AwaitDelivery => 2,
    }]);
    ContentDigestV2(*hasher.finalize().as_bytes())
}

pub fn sender_resume_intent(
    manifest_digest: ContentDigestV2,
    accept_body_digest: ContentDigestV2,
    request: &ResumeRequestV2,
) -> Result<SenderResumeIntentV2, ManifestV2DataError> {
    for intent in [
        SenderResumeIntentV2::ContinueData,
        SenderResumeIntentV2::AwaitDelivery,
    ] {
        if request.sender_checkpoint_digest
            == sender_checkpoint_digest(manifest_digest, accept_body_digest, intent)
        {
            return Ok(intent);
        }
    }
    Err(ManifestV2DataError::InvalidLedger(
        "sender reconnect intent is invalid".into(),
    ))
}

fn validate_block(
    entry: &ManifestEntryV2,
    checkpoint: &ReceiverEntryCheckpointV2,
    block: &EntryBlockV2,
    smart_blocks: bool,
) -> Result<EntryEncodingV2, ManifestV2DataError> {
    let start = checkpoint
        .start
        .ok_or_else(|| ManifestV2DataError::InvalidLedger("entry start is missing".into()))?;
    let expected_offset = block
        .block_index
        .checked_mul(start.plaintext_block_bytes as u64)
        .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
    let end = block
        .plaintext_offset
        .checked_add(block.plaintext_length as u64)
        .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
    if block.identity != start.identity
        || block.entry_id != entry.entry_id
        || block.block_index != checkpoint.next_plaintext_block
        || block.plaintext_offset != expected_offset
        || end > entry.plaintext_size
        || block.plaintext_length == 0
        || block.plaintext_length > start.plaintext_block_bytes
        || block.encoded_bytes.is_empty()
        || block.encoded_bytes.len() > MAX_MANIFEST_V2_BLOCK_ENCODED_BYTES as usize
        || end < entry.plaintext_size && block.plaintext_length != start.plaintext_block_bytes
    {
        return Err(ManifestV2DataError::BlockOrder);
    }

    // Only negotiated Smart uses the existing lengths as an unambiguous
    // discriminator. The frozen entry encoding remains valid on older paths.
    let plain = block.plaintext_length as usize;
    let encoded = block.encoded_bytes.len();
    if smart_blocks {
        match encoded.cmp(&plain) {
            std::cmp::Ordering::Less => Ok(EntryEncodingV2::Zstd),
            std::cmp::Ordering::Equal => Ok(EntryEncodingV2::Identity),
            std::cmp::Ordering::Greater => Err(ManifestV2DataError::BlockOrder),
        }
    } else if start.encoding == EntryEncodingV2::Identity && plain != encoded {
        Err(ManifestV2DataError::BlockOrder)
    } else {
        Ok(start.encoding)
    }
}

#[cfg(test)]
#[path = "manifest_v2_engine_tests.rs"]
mod tests;

#[cfg(test)]
fn select_entry_encoding(entry: &ManifestEntryV2, policy: CompressionPolicyV2) -> EntryEncodingV2 {
    initial_entry_encoding(entry, policy)
}

async fn prepare_sender_entry_encodings(
    job: &CanonicalTransferJob,
    delivery_record: &mut SenderDeliveryRecordV2,
    offer: &ManifestOfferV2,
) -> Result<(), ManifestV2DataError> {
    if !delivery_record.requires_entry_encoding_migration() {
        return Ok(());
    }
    let encodings = match delivery_record.phase() {
        SenderTransferPhaseV2::Offering => offer
            .manifest
            .entries
            .iter()
            .map(|entry| initial_entry_encoding(entry, offer.manifest.compression_policy))
            .collect(),
        SenderTransferPhaseV2::Transferring => {
            let mut encodings = Vec::with_capacity(offer.manifest.entries.len());
            for entry in &offer.manifest.entries {
                encodings.push(
                    legacy_entry_encoding(job, entry, offer.manifest.compression_policy).await?,
                );
            }
            encodings
        }
        SenderTransferPhaseV2::WaitingForReceiverSave
        | SenderTransferPhaseV2::Delivered
        | SenderTransferPhaseV2::Failed
        | SenderTransferPhaseV2::Canceled => return Ok(()),
    };
    delivery_record
        .freeze_entry_encodings(offer, encodings)
        .map_err(ManifestV2DataError::Delivery)
}

async fn legacy_entry_encoding(
    job: &CanonicalTransferJob,
    entry: &ManifestEntryV2,
    policy: CompressionPolicyV2,
) -> Result<EntryEncodingV2, ManifestV2DataError> {
    if entry.kind == ManifestEntryKindV2::Directory {
        return Ok(EntryEncodingV2::Identity);
    }
    match policy {
        CompressionPolicyV2::Never => Ok(EntryEncodingV2::Identity),
        CompressionPolicyV2::Always => Ok(EntryEncodingV2::Zstd),
        CompressionPolicyV2::Smart => {
            let source = job.source_for_sealed_entry(entry.entry_id)?;
            let mut file = source.open().await?;
            let mut sample = vec![0_u8; LEGACY_SMART_COMPRESSION_SAMPLE_BYTES];
            let read = file.read(&mut sample).await?;
            sample.truncate(read);
            if sample.is_empty() {
                return Ok(EntryEncodingV2::Identity);
            }
            let compressed = zstd::bulk::compress(&sample, ZSTD_COMPRESSION_LEVEL)
                .map_err(|_| ManifestV2DataError::InvalidCompressedBlock)?;
            Ok(if compressed.len() < sample.len() {
                EntryEncodingV2::Zstd
            } else {
                EntryEncodingV2::Identity
            })
        }
    }
}

fn encode_block(
    encoding: EntryEncodingV2,
    plaintext: Vec<u8>,
) -> Result<Vec<u8>, ManifestV2DataError> {
    let encoded = match encoding {
        EntryEncodingV2::Identity => Ok(plaintext),
        EntryEncodingV2::Zstd => zstd::bulk::compress(&plaintext, ZSTD_COMPRESSION_LEVEL)
            .map_err(|_| ManifestV2DataError::InvalidCompressedBlock),
    }?;
    if encoded.is_empty() || encoded.len() > MAX_MANIFEST_V2_BLOCK_ENCODED_BYTES as usize {
        return Err(ManifestV2DataError::InvalidCompressedBlock);
    }
    Ok(encoded)
}

fn decode_block(
    encoding: EntryEncodingV2,
    mut block: EntryBlockV2,
) -> Result<EntryBlockV2, ManifestV2DataError> {
    let expected = block.plaintext_length as usize;
    match encoding {
        EntryEncodingV2::Identity => {}
        EntryEncodingV2::Zstd => {
            block.encoded_bytes = zstd::bulk::decompress(&block.encoded_bytes, expected)
                .map_err(|_| ManifestV2DataError::InvalidCompressedBlock)?;
        }
    }
    if block.encoded_bytes.len() != expected {
        return Err(ManifestV2DataError::InvalidCompressedBlock);
    }
    Ok(block)
}

async fn recv_entry_result<C>(
    connection: &mut C,
    identity: JobGenerationV2,
    entry_id: u32,
) -> Result<EntryResultV2, ManifestV2DataError>
where
    C: ManifestV2FrameConnection,
{
    match connection.recv_manifest_v2_frame().await? {
        ManifestV2Frame::EntryResult(result)
            if result.identity == identity && result.entry_id == entry_id =>
        {
            Ok(result)
        }
        _ => Err(ManifestV2DataError::UnexpectedFrame(
            "waiting for EntryResult",
        )),
    }
}

fn validate_entry_result(
    entry: &ManifestEntryV2,
    identity: JobGenerationV2,
    completion: EntryCompleteV2,
    result: &EntryResultV2,
) -> Result<(), ManifestV2DataError> {
    let expected_result = match completion.completion_choice {
        EntryCompletionChoiceV2::PayloadComplete => EntryResultKindV2::Saved,
        EntryCompletionChoiceV2::ReuseChosen => EntryResultKindV2::ReusedExisting,
    };
    if result.identity != identity
        || result.entry_id != entry.entry_id
        || result.result != expected_result
        || result.final_size != entry.plaintext_size
        || entry.kind == ManifestEntryKindV2::Directory && result.final_digest.is_some()
        || entry.kind == ManifestEntryKindV2::RegularFile && result.final_digest.is_none()
        || entry.kind == ManifestEntryKindV2::RegularFile
            && result.final_digest != Some(completion.final_digest)
    {
        return Err(ManifestV2DataError::FinalMismatch);
    }
    Ok(())
}

fn update_completion_set(
    hasher: &mut blake3::Hasher,
    completion: EntryCompleteV2,
) -> Result<(), ManifestV2DataError> {
    let bytes = encode_manifest_v2_frame(&ManifestV2Frame::EntryComplete(completion))?;
    hasher.update(&(bytes.len() as u32).to_be_bytes());
    hasher.update(&bytes);
    Ok(())
}

fn handle_sender_control(
    frame: ManifestV2Frame,
    identity: JobGenerationV2,
) -> Result<(), ManifestV2DataError> {
    match frame {
        ManifestV2Frame::Cancel(cancel) if cancel.identity == identity => {
            Err(ManifestV2DataError::UnexpectedFrame("peer canceled job"))
        }
        ManifestV2Frame::Error(error) if error.identity == identity => Err(
            ManifestV2DataError::UnexpectedFrame("peer reported failure"),
        ),
        _ => Err(ManifestV2DataError::UnexpectedFrame(
            "sending entry payload",
        )),
    }
}

fn empty_digest() -> ContentDigestV2 {
    ContentDigestV2(*blake3::hash(&[]).as_bytes())
}
