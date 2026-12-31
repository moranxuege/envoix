//! Receiver-owned local destination planning and same-storage staging.

#[path = "receiver_blocks.rs"]
mod receiver_blocks;

use crate::local_file::{open_private, open_read_only};
use receiver_blocks::{Revision, VerifiedBlocks};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::ffi::CString;

use async_trait::async_trait;
use envoix_protocol::manifest_v2::{
    ContentDigestV2, JobIdV2, MAX_MANIFEST_V2_COMPONENT_BYTES, MAX_MANIFEST_V2_ENTRIES,
    ManifestEntryKindV2, ManifestEntryV2, ManifestOfferV2, ManifestRootV2, ManifestV2,
    build_manifest_offer_v2,
};
use envoix_protocol::manifest_v2_frames::{
    EntryBlockV2, EntryCompletionChoiceV2, EntryDispositionV2, EntryPlanV2, EntryResultKindV2,
    EntryStartV2, JobGenerationV2, ManifestAcceptV2, ProofCapabilityV2, RootPlanV2,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::{ManifestV2DataError, ManifestV2PayloadSink, SavedEntryV2, VerifiedEntryV2};

pub const POST_SAVE_RESERVE_BYTES: u64 = 64 * 1024 * 1024;
pub const AUTO_RECEIVE_PLAINTEXT_LIMIT_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const COPY_BUFFER_BYTES: usize = 1024 * 1024;
const LOCAL_SAVE_LEDGER_SCHEMA_VERSION: u16 = 1;
// Limit crash-time adoption to at most one block of small direct files.
// Directories, large files and explicit copies keep individual save barriers.
const MAX_SAVE_BATCH_ROOTS: usize = 64;
const MAX_SAVE_BATCH_BYTES: u64 = crate::block_tree::BLOCK;
static NEXT_RENAME_PROBE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationModeV2 {
    DirectSave,
    CopyAfterVerify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DestinationDecisionV2 {
    UseDirectSave,
    ContinueWithCopyAfterVerify,
}

/// Returns bytes currently allocatable by an ordinary user on the storage
/// domain containing `path`. The provider must already have authorized and
/// created the directory; an unknown result is never treated as unlimited.
pub fn local_allocatable_bytes(path: &Path) -> Result<u64, DestinationPlanErrorV2> {
    #[cfg(not(windows))]
    {
        let stats = rustix::fs::statvfs(path)
            .map_err(|error| std::io::Error::from_raw_os_error(error.raw_os_error()))?;
        stats
            .f_bavail
            .checked_mul(stats.f_frsize)
            .ok_or(DestinationPlanErrorV2::SpaceOverflow)
    }
    #[cfg(windows)]
    {
        // `rustix::fs` is gated out on Windows, so the quota-aware free space
        // has to come from Win32 directly.
        use std::os::windows::ffi::OsStrExt as _;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let mut directory: Vec<u16> = path.as_os_str().encode_wide().collect();
        directory.push(0);
        let mut available_to_caller: u64 = 0;
        // SAFETY: `directory` is a NUL-terminated UTF-16 buffer that outlives
        // the call, and the out-parameter is a live `u64`. The two unwanted
        // out-parameters are optional and documented to accept null. There is
        // no safe std equivalent: `available_space` is not in std, and this is
        // the only call that reports the *user's* quota rather than the
        // volume's raw free space.
        let queried = unsafe {
            GetDiskFreeSpaceExW(
                directory.as_ptr(),
                &mut available_to_caller,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if queried == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(available_to_caller)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StorageDomainIdentityV2 {
    pub provider: String,
    pub opaque_volume_id: String,
    pub stable_object_identity: bool,
}

#[derive(Clone)]
pub struct DestinationRequestV2 {
    pub target_directory: PathBuf,
    pub copy_staging_directory: Option<PathBuf>,
    pub decision: DestinationDecisionV2,
    pub target_allocatable_bytes: Option<u64>,
    pub staging_allocatable_bytes: Option<u64>,
    pub stable_object_identity: bool,
    pub exceptional_transfer_approved: bool,
    /// Platform providers may allocate public root names before Accept. When
    /// supplied, the private staging plan must preserve them exactly.
    pub preplanned_root_names: Option<Vec<RootPlanV2>>,
}

impl fmt::Debug for DestinationRequestV2 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DestinationRequestV2")
            .field("target_directory", &"<redacted>")
            .field(
                "copy_staging_directory",
                &self.copy_staging_directory.as_ref().map(|_| "<redacted>"),
            )
            .field("decision", &self.decision)
            .field("target_allocatable_bytes", &self.target_allocatable_bytes)
            .field("staging_allocatable_bytes", &self.staging_allocatable_bytes)
            .field("stable_object_identity", &self.stable_object_identity)
            .field(
                "exceptional_transfer_approved",
                &self.exceptional_transfer_approved,
            )
            .field(
                "preplanned_root_name_count",
                &self.preplanned_root_names.as_ref().map(Vec::len),
            )
            .finish()
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DestinationWritePlanV2 {
    pub job_id: JobIdV2,
    pub generation: u32,
    pub mode: DestinationModeV2,
    pub storage_domain: StorageDomainIdentityV2,
    pub plan_revision: u32,
    pub root_plans: Vec<RootPlanV2>,
    pub exceptional_transfer_approved: bool,
    target_directory: PathBuf,
    staging_directory: PathBuf,
    reservations: Vec<PathBuf>,
    reuse_entry_ids: Vec<u32>,
}

impl fmt::Debug for DestinationWritePlanV2 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DestinationWritePlanV2")
            .field("job_id", &self.job_id)
            .field("generation", &self.generation)
            .field("mode", &self.mode)
            .field("storage_domain", &self.storage_domain)
            .field("plan_revision", &self.plan_revision)
            .field("root_plan_count", &self.root_plans.len())
            .field("target_directory", &"<redacted>")
            .field("staging_directory", &"<redacted>")
            .field("reservation_count", &self.reservations.len())
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum DestinationPlanErrorV2 {
    #[error("destination requires explicit CopyAfterVerify approval")]
    CopyDecisionRequired,
    #[error("CopyAfterVerify requires an app-owned staging directory")]
    MissingCopyStaging,
    #[error("destination provider cannot guarantee no-overwrite finalization")]
    UnsupportedProvider,
    #[error("destination capacity is unknown")]
    UnknownCapacity,
    #[error("exceptional transfer requires receiver approval before payload")]
    ExceptionalTransferApprovalRequired,
    #[error("destination requires {required} bytes but only {available} are allocatable")]
    InsufficientSpace { required: u64, available: u64 },
    #[error("destination space projection overflowed")]
    SpaceOverflow,
    #[error("destination name space is exhausted")]
    NameExhausted,
    #[error("destination plan no longer owns its reserved name")]
    ReservationLost,
    #[error("an external object took the reserved destination name")]
    LateCollision,
    #[error("destination namespace changed after the accepted name plan")]
    DestinationContended,
    #[error("destination source object changed during reuse")]
    ReusedObjectLost,
    #[error("destination entry state is invalid")]
    InvalidEntryState,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl DestinationWritePlanV2 {
    pub async fn create(
        offer: &ManifestOfferV2,
        mut request: DestinationRequestV2,
    ) -> Result<Self, DestinationPlanErrorV2> {
        fs::create_dir_all(&request.target_directory).await?;
        request.target_directory = fs::canonicalize(&request.target_directory).await?;
        if let Some(staging) = &request.copy_staging_directory {
            fs::create_dir_all(staging).await?;
            request.copy_staging_directory = Some(fs::canonicalize(staging).await?);
        }
        let target_available = request
            .target_allocatable_bytes
            .ok_or(DestinationPlanErrorV2::UnknownCapacity)?;
        let exceptional_transfer = offer.manifest.totals.total_plaintext_bytes
            > AUTO_RECEIVE_PLAINTEXT_LIMIT_BYTES
            || offer.manifest.totals.total_plaintext_bytes > target_available / 2;
        if exceptional_transfer && !request.exceptional_transfer_approved {
            return Err(DestinationPlanErrorV2::ExceptionalTransferApprovalRequired);
        }
        let direct_supported = exclusive_rename_supported()
            && exclusive_rename_probe(&request.target_directory).await?;
        let mode = match request.decision {
            DestinationDecisionV2::UseDirectSave if direct_supported => {
                DestinationModeV2::DirectSave
            }
            DestinationDecisionV2::UseDirectSave => {
                return Err(DestinationPlanErrorV2::CopyDecisionRequired);
            }
            DestinationDecisionV2::ContinueWithCopyAfterVerify => {
                DestinationModeV2::CopyAfterVerify
            }
        };
        if mode == DestinationModeV2::CopyAfterVerify && !direct_supported {
            // Copy still ends in a destination-local no-overwrite rename.
            return Err(DestinationPlanErrorV2::UnsupportedProvider);
        }
        let copy_staging_same_domain = if mode == DestinationModeV2::CopyAfterVerify {
            let staging = request
                .copy_staging_directory
                .as_ref()
                .ok_or(DestinationPlanErrorV2::MissingCopyStaging)?;
            fs::create_dir_all(staging).await?;
            same_storage_domain(&request.target_directory, staging).await?
        } else {
            false
        };
        // Reject impossible budgets before hashing potentially large public files.
        validate_space(0, &request, mode, copy_staging_same_domain, 0)?;
        let reuse_entry_ids = discover_known_reuse_entries(
            offer,
            &request.target_directory,
            request.stable_object_identity,
            None,
        )
        .await?;
        let payload = payload_allocation(&offer.manifest, &reuse_entry_ids)?;
        validate_space(payload, &request, mode, copy_staging_same_domain, 0)?;
        let job_hex = encode_job_id(offer.manifest.job_id);
        let staging_directory = match mode {
            DestinationModeV2::DirectSave => request
                .target_directory
                .join(".envoix-staging-v2")
                .join(&job_hex),
            DestinationModeV2::CopyAfterVerify => request
                .copy_staging_directory
                .ok_or(DestinationPlanErrorV2::MissingCopyStaging)?
                .join("envoix-staging-v2")
                .join(&job_hex),
        };
        fs::create_dir_all(&staging_directory).await?;
        restrict_private_directory(&staging_directory).await?;
        let reservation_directory = request.target_directory.join(".envoix-reservations-v2");
        fs::create_dir_all(&reservation_directory).await?;
        restrict_private_directory(&reservation_directory).await?;
        let mut occupied_names = destination_names(&request.target_directory).await?;
        let mut root_plans = Vec::with_capacity(offer.manifest.roots.len());
        let mut reservations = Vec::with_capacity(offer.manifest.roots.len());
        if let Some(preplanned) = request.preplanned_root_names.take() {
            validate_preplanned_roots(&offer.manifest, &preplanned)?;
            for root in preplanned {
                let reservation = reserve_exact_name(
                    &reservation_directory,
                    &root.planned_name,
                    &mut occupied_names,
                    offer.manifest.job_id,
                    root.root_id,
                )
                .await?;
                root_plans.push(root);
                reservations.push(reservation);
            }
        } else {
            for root in &offer.manifest.roots {
                let base = provider_safe_component(&root.requested_name);
                let preserve_extension = offer.manifest.entries[root.root_entry_id as usize].kind
                    == ManifestEntryKindV2::RegularFile;
                let (planned_name, reservation) = reserve_keep_both_name(
                    &reservation_directory,
                    &base,
                    preserve_extension,
                    &mut occupied_names,
                    offer.manifest.job_id,
                    root.root_id,
                )
                .await?;
                root_plans.push(RootPlanV2 {
                    root_id: root.root_id,
                    planned_name,
                });
                reservations.push(reservation);
            }
        }
        Ok(Self {
            job_id: offer.manifest.job_id,
            generation: offer.manifest.generation,
            mode,
            storage_domain: local_storage_domain(
                &request.target_directory,
                request.stable_object_identity,
            )
            .await?,
            plan_revision: 1,
            root_plans,
            exceptional_transfer_approved: exceptional_transfer,
            target_directory: request.target_directory,
            staging_directory,
            reservations,
            reuse_entry_ids,
        })
    }

    pub fn target_path_for_root(&self, root_id: u32) -> Option<PathBuf> {
        self.root_plans
            .get(root_id as usize)
            .filter(|plan| plan.root_id == root_id)
            .map(|plan| self.target_directory.join(&plan.planned_name))
    }

    pub async fn validate_resume_request(
        &self,
        offer: &ManifestOfferV2,
        request: &DestinationRequestV2,
    ) -> Result<(), DestinationPlanErrorV2> {
        self.validate_resume_location(offer, request).await?;
        // This is a replay of the original offer, before any data checkpoint.
        // Only the original reuse choices can reduce the storage budget.
        if !self.reuse_entry_ids.is_empty()
            && discover_known_reuse_entries(
                offer,
                &self.target_directory,
                self.storage_domain.stable_object_identity,
                Some(&self.reuse_entry_ids),
            )
            .await?
                != self.reuse_entry_ids
        {
            return Err(DestinationPlanErrorV2::ReusedObjectLost);
        }
        let payload = payload_allocation(&offer.manifest, &self.reuse_entry_ids)?;
        self.validate_capacity(payload, request, 0).await
    }

    /// Check the saved location and consent before touching any staged files.
    /// Data reconnects additionally check capacity after reconciliation.
    pub async fn validate_resume_location(
        &self,
        offer: &ManifestOfferV2,
        request: &DestinationRequestV2,
    ) -> Result<(), DestinationPlanErrorV2> {
        self.validate_shape()?;
        let target = fs::canonicalize(&request.target_directory).await?;
        let mode_matches = matches!(
            (self.mode, request.decision),
            (
                DestinationModeV2::DirectSave,
                DestinationDecisionV2::UseDirectSave
            ) | (
                DestinationModeV2::CopyAfterVerify,
                DestinationDecisionV2::ContinueWithCopyAfterVerify
            )
        );
        if self.job_id != offer.manifest.job_id
            || self.generation != offer.manifest.generation
            || self.root_plans.len() != offer.manifest.roots.len()
            || self.target_directory != target
            || self.storage_domain.stable_object_identity != request.stable_object_identity
            || !mode_matches
            || self.exceptional_transfer_approved && !request.exceptional_transfer_approved
            || request
                .preplanned_root_names
                .as_ref()
                .is_some_and(|roots| roots != &self.root_plans)
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        if self.mode == DestinationModeV2::CopyAfterVerify {
            let staging = request
                .copy_staging_directory
                .as_ref()
                .ok_or(DestinationPlanErrorV2::MissingCopyStaging)?;
            let staging = fs::canonicalize(staging).await?;
            if !self
                .staging_directory
                .starts_with(staging.join("envoix-staging-v2"))
            {
                return Err(DestinationPlanErrorV2::InvalidEntryState);
            }
        }
        let current_domain = local_storage_domain(
            &self.target_directory,
            self.storage_domain.stable_object_identity,
        )
        .await?;
        if current_domain != self.storage_domain {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        Ok(())
    }

    async fn validate_capacity(
        &self,
        payload: u64,
        request: &DestinationRequestV2,
        retained: u64,
    ) -> Result<(), DestinationPlanErrorV2> {
        let copy_staging_same_domain = if self.mode == DestinationModeV2::CopyAfterVerify {
            same_storage_domain(
                &self.target_directory,
                request
                    .copy_staging_directory
                    .as_deref()
                    .ok_or(DestinationPlanErrorV2::MissingCopyStaging)?,
            )
            .await?
        } else {
            false
        };
        validate_space(
            payload,
            request,
            self.mode,
            copy_staging_same_domain,
            retained,
        )
    }

    fn validate_shape(&self) -> Result<(), DestinationPlanErrorV2> {
        let unique_root_names = self
            .root_plans
            .iter()
            .map(|root| name_equivalence_key(&root.planned_name))
            .collect::<HashSet<_>>();
        let unique_reservations = self.reservations.iter().collect::<HashSet<_>>();
        if self.job_id.0 == [0; 16]
            || self.generation == 0
            || self.plan_revision == 0
            || self.root_plans.is_empty()
            || self.root_plans.len() != self.reservations.len()
            || unique_root_names.len() != self.root_plans.len()
            || unique_reservations.len() != self.reservations.len()
            || self
                .reuse_entry_ids
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || self.root_plans.iter().enumerate().any(|(index, root)| {
                root.root_id != index as u32
                    || root.planned_name.is_empty()
                    || provider_safe_component(&root.planned_name) != root.planned_name
            })
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        let reservation_directory = self.target_directory.join(".envoix-reservations-v2");
        if self.reservations.iter().any(|reservation| {
            reservation.parent() != Some(reservation_directory.as_path())
                || reservation.extension().and_then(|value| value.to_str()) != Some("reservation")
        }) {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        if self.mode == DestinationModeV2::DirectSave
            && !self
                .staging_directory
                .starts_with(self.target_directory.join(".envoix-staging-v2"))
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        Ok(())
    }

    pub fn create_initial_accept(
        &self,
        offer: &ManifestOfferV2,
    ) -> Result<ManifestAcceptV2, DestinationPlanErrorV2> {
        if self.job_id != offer.manifest.job_id
            || self.generation != offer.manifest.generation
            || self.root_plans.len() != offer.manifest.roots.len()
            || self.reuse_entry_ids.iter().any(|entry_id| {
                let Some(entry) = offer.manifest.entries.get(*entry_id as usize) else {
                    return true;
                };
                let root = &offer.manifest.roots[entry.root_id as usize];
                entry.entry_id != *entry_id
                    || entry.entry_id != root.root_entry_id
                    || entry.kind != ManifestEntryKindV2::RegularFile
                    || !matches!(
                        entry.content_digest,
                        envoix_protocol::manifest_v2::EntryContentDigestV2::Known(_)
                    )
            })
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        let mut accept_nonce = [0_u8; 32];
        let mut proof_capability = [0_u8; 32];
        getrandom::fill(&mut accept_nonce)
            .map_err(|_| std::io::Error::other("receiver entropy unavailable"))?;
        getrandom::fill(&mut proof_capability)
            .map_err(|_| std::io::Error::other("receiver entropy unavailable"))?;
        if proof_capability == [0; 32] {
            return Err(std::io::Error::other("receiver entropy unavailable").into());
        }
        Ok(ManifestAcceptV2 {
            identity: JobGenerationV2 {
                job_id: self.job_id,
                generation: self.generation,
            },
            manifest_digest: offer.structural_digest,
            accept_nonce,
            proof_capability: ProofCapabilityV2(proof_capability),
            plan_revision: self.plan_revision,
            root_plans: self.root_plans.clone(),
            entry_plans: offer
                .manifest
                .entries
                .iter()
                .map(|entry| EntryPlanV2 {
                    entry_id: entry.entry_id,
                    disposition: if self.reuse_entry_ids.binary_search(&entry.entry_id).is_ok() {
                        EntryDispositionV2::ReuseExisting
                    } else {
                        EntryDispositionV2::ReceivePayload
                    },
                    next_plaintext_block: 0,
                })
                .collect(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct DestinationPlanStoreV2 {
    directory: PathBuf,
}

impl DestinationPlanStoreV2 {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub async fn save(&self, plan: &DestinationWritePlanV2) -> Result<(), DestinationPlanErrorV2> {
        plan.validate_shape()?;
        fs::create_dir_all(&self.directory).await?;
        restrict_private_directory(&self.directory).await?;
        let final_path = self.path(plan.job_id, plan.generation);
        let bytes = serde_json::to_vec(plan)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        crate::persistence_v2::save_snapshot(final_path, &bytes).await?;
        Ok(())
    }

    pub async fn load(
        &self,
        job_id: JobIdV2,
        generation: u32,
    ) -> Result<Option<DestinationWritePlanV2>, DestinationPlanErrorV2> {
        let bytes = match fs::read(self.path(job_id, generation)).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let plan: DestinationWritePlanV2 = serde_json::from_slice(&bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        plan.validate_shape()?;
        Ok(Some(plan))
    }

    fn path(&self, job_id: JobIdV2, generation: u32) -> PathBuf {
        self.directory.join(format!(
            "destination-{}-{generation}.json",
            encode_job_id(job_id)
        ))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RootCheck {
    Direct,
    Copy,
    Adoption,
}

enum PayloadHash {
    Streaming(Box<blake3::Hasher>, Revision),
    Indexed(Box<VerifiedBlocks>),
}

impl PayloadHash {
    fn revision(&self) -> &Revision {
        match self {
            Self::Streaming(_, revision) => revision,
            Self::Indexed(blocks) => &blocks.revision,
        }
    }
}

struct OpenPayload {
    file: fs::File,
    hasher: PayloadHash,
    bytes: u64,
    fully_synced: bool,
}

// A job can reuse 1,024 roots. Retain the verified open object's revision
// instead of keeping one descriptor per root until the whole job commits.
#[derive(Eq, PartialEq)]
struct ReuseObject {
    revision: Revision,
    #[cfg(windows)]
    file_key: (u32, u32, u32),
    digest: ContentDigestV2,
    final_name: String,
}

impl ReuseObject {
    async fn verify(
        directory: &Path,
        root: &ManifestRootV2,
        entry: &ManifestEntryV2,
        digest: ContentDigestV2,
    ) -> Result<Option<Self>, DestinationPlanErrorV2> {
        if entry.entry_id != root.root_entry_id || entry.kind != ManifestEntryKindV2::RegularFile {
            return Ok(None);
        }
        let final_name = provider_safe_component(&root.requested_name);
        let path = directory.join(&final_name);
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_file() && metadata.len() == entry.plaintext_size => {
                metadata
            }
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let (mut file, opened) = open_read_only(&path, false).await?;
        let revision = Revision::of(&opened);
        if revision != Revision::of(&metadata)
            || hash_open_file(&mut file, entry.plaintext_size).await? != Some(digest)
            || revision != Revision::of(&file.metadata().await?)
            || revision != Revision::of(&fs::symlink_metadata(&path).await?)
        {
            return Ok(None);
        }
        Ok(Some(Self {
            revision,
            #[cfg(windows)]
            file_key: crate::local_file::checked_windows_file_key(&file, false)?,
            digest,
            final_name,
        }))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum SavedRootResultV2 {
    Saved,
    ReusedExisting,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum RootSaveStateV2 {
    Pending,
    FinalizeIntent {
        expected_object: ObjectIdentityV2,
        plan_revision: u32,
        planned_name: String,
        reservation: PathBuf,
        idempotency_key: [u8; 16],
    },
    Saved {
        result: SavedRootResultV2,
        final_name: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum ObjectIdentityV2 {
    Stable { volume: u64, object: u64 },
    ExactContent { root_digest: ContentDigestV2 },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct LocalSaveLedgerV2 {
    schema_version: u16,
    job_id: JobIdV2,
    generation: u32,
    manifest_digest: ContentDigestV2,
    roots: Vec<RootSaveStateV2>,
}

pub struct LocalDestinationProviderV2 {
    plan: DestinationWritePlanV2,
    manifest: ManifestV2,
    entry_paths: Vec<PathBuf>,
    entry_overrides: Vec<Option<String>>,
    payloads: HashMap<u32, OpenPayload>,
    resumed_blocks: HashMap<u32, VerifiedBlocks>,
    verified_stamps: HashMap<u32, ContentDigestV2>,
    #[cfg(test)]
    finalization_rehash_bytes: AtomicU64,
    #[cfg(test)]
    save_ledger_writes: AtomicU64,
    #[cfg(test)]
    save_ledger_bytes: AtomicU64,
    reuse_objects: HashMap<u32, ReuseObject>,
    save_ledger_path: PathBuf,
    save_ledger: LocalSaveLedgerV2,
}

impl fmt::Debug for LocalDestinationProviderV2 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalDestinationProviderV2")
            .field("plan", &self.plan)
            .field("entry_count", &self.manifest.entries.len())
            .field("open_payload_count", &self.payloads.len())
            .field("reuse_count", &self.reuse_objects.len())
            .finish()
    }
}

impl LocalDestinationProviderV2 {
    pub async fn new(
        mut plan: DestinationWritePlanV2,
        manifest: ManifestV2,
    ) -> Result<Self, DestinationPlanErrorV2> {
        plan.validate_shape()?;
        if plan.job_id != manifest.job_id
            || plan.generation != manifest.generation
            || plan.root_plans.len() != manifest.roots.len()
            || plan.reuse_entry_ids.iter().any(|entry_id| {
                let Some(entry) = manifest.entries.get(*entry_id as usize) else {
                    return true;
                };
                let root = &manifest.roots[entry.root_id as usize];
                entry.entry_id != *entry_id
                    || entry.entry_id != root.root_entry_id
                    || entry.kind != ManifestEntryKindV2::RegularFile
                    || !matches!(
                        entry.content_digest,
                        envoix_protocol::manifest_v2::EntryContentDigestV2::Known(_)
                    )
            })
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        let current_domain = local_storage_domain(
            &plan.target_directory,
            plan.storage_domain.stable_object_identity,
        )
        .await?;
        if current_domain != plan.storage_domain {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        if fs::canonicalize(&plan.target_directory).await? != plan.target_directory {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        let plan_store =
            DestinationPlanStoreV2::new(plan.target_directory.join(".envoix-ledgers-v2"));
        if let Some(durable_plan) = plan_store.load(plan.job_id, plan.generation).await? {
            if durable_plan.plan_revision < plan.plan_revision
                || durable_plan.storage_domain != plan.storage_domain
                || durable_plan.plan_revision == plan.plan_revision && durable_plan != plan
            {
                return Err(DestinationPlanErrorV2::InvalidEntryState);
            }
            plan = durable_plan;
        } else {
            plan_store.save(&plan).await?;
        }
        fs::create_dir_all(&plan.staging_directory).await?;
        if fs::canonicalize(&plan.staging_directory).await? != plan.staging_directory {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        restrict_private_directory(&plan.staging_directory).await?;
        let (entry_paths, entry_overrides) = build_entry_paths(&plan, &manifest)?;
        let save_ledger_path = plan
            .target_directory
            .join(".envoix-ledgers-v2")
            .join(format!(
                "save-{}-{}.json",
                encode_job_id(plan.job_id),
                plan.generation
            ));
        let manifest_digest = build_manifest_offer_v2(manifest.clone())
            .map_err(|_| DestinationPlanErrorV2::InvalidEntryState)?
            .structural_digest;
        let save_ledger = match fs::read(&save_ledger_path).await {
            Ok(bytes) => serde_json::from_slice::<LocalSaveLedgerV2>(&bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LocalSaveLedgerV2 {
                schema_version: LOCAL_SAVE_LEDGER_SCHEMA_VERSION,
                job_id: plan.job_id,
                generation: plan.generation,
                manifest_digest,
                roots: vec![RootSaveStateV2::Pending; manifest.roots.len()],
            },
            Err(error) => return Err(error.into()),
        };
        if save_ledger.schema_version != LOCAL_SAVE_LEDGER_SCHEMA_VERSION
            || save_ledger.job_id != plan.job_id
            || save_ledger.generation != plan.generation
            || save_ledger.manifest_digest != manifest_digest
            || save_ledger.roots.len() != manifest.roots.len()
            || save_ledger.roots.iter().any(|state| match state {
                RootSaveStateV2::Pending => false,
                RootSaveStateV2::FinalizeIntent {
                    plan_revision,
                    planned_name,
                    reservation,
                    idempotency_key,
                    ..
                } => {
                    *plan_revision == 0
                        || planned_name.is_empty()
                        || reservation.extension().and_then(|value| value.to_str())
                            != Some("reservation")
                        || *idempotency_key == [0; 16]
                }
                RootSaveStateV2::Saved { final_name, .. } => {
                    final_name.is_empty()
                        || provider_safe_component(final_name) != final_name.as_str()
                }
            })
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState);
        }
        Ok(Self {
            plan,
            manifest,
            entry_paths,
            entry_overrides,
            payloads: HashMap::new(),
            resumed_blocks: HashMap::new(),
            verified_stamps: HashMap::new(),
            #[cfg(test)]
            finalization_rehash_bytes: AtomicU64::new(0),
            #[cfg(test)]
            save_ledger_writes: AtomicU64::new(0),
            #[cfg(test)]
            save_ledger_bytes: AtomicU64::new(0),
            reuse_objects: HashMap::new(),
            save_ledger_path,
            save_ledger,
        })
    }

    pub fn plan(&self) -> &DestinationWritePlanV2 {
        &self.plan
    }

    /// Reconcile only receiver-owned staging before reporting a resume boundary.
    /// Saved roots remain under the save-intent adoption protocol.
    pub async fn reconcile_resume(
        &mut self,
        ledger: &mut crate::ReceiverDataPlaneLedgerV2,
        store: &crate::ReceiverDataPlaneStoreV2,
    ) -> Result<(), ManifestV2DataError> {
        self.reconcile_resume_with_repair(ledger, store, false)
            .await
    }

    /// Only reconciled, locally available bytes offset the staging budget.
    /// The sender must not see a boundary until this check succeeds.
    pub async fn reconcile_and_admit_resume(
        &mut self,
        ledger: &mut crate::ReceiverDataPlaneLedgerV2,
        store: &crate::ReceiverDataPlaneStoreV2,
        request: &DestinationRequestV2,
        supports_repair: bool,
    ) -> Result<(), ManifestV2DataError> {
        self.reconcile_resume_with_repair(ledger, store, supports_repair)
            .await?;
        if !ledger.has_committed_results() {
            let payload = payload_allocation(&self.manifest, self.reuse_objects.keys())?;
            let retained = ledger.staged_payload_bytes(&self.manifest)?;
            self.plan
                .validate_capacity(payload, request, retained)
                .await?;
        }
        Ok(())
    }

    pub async fn reconcile_resume_with_repair(
        &mut self,
        ledger: &mut crate::ReceiverDataPlaneLedgerV2,
        store: &crate::ReceiverDataPlaneStoreV2,
        supports_repair: bool,
    ) -> Result<(), ManifestV2DataError> {
        ledger.validate(&self.manifest)?;
        self.resumed_blocks.clear();
        self.verified_stamps.clear();
        self.reuse_objects.clear();
        ledger.repairs.clear();
        let mut repair_budget = if supports_repair {
            envoix_protocol::manifest_v2_frames::MAX_REPAIR_BITMAP_BYTES
        } else {
            0
        };
        for (entry_id, digest) in ledger.pending_reuse_entries() {
            let entry = &self.manifest.entries[entry_id as usize];
            let reuse = self
                .try_open_reuse(entry, digest)
                .await?
                .ok_or(DestinationPlanErrorV2::ReusedObjectLost)?;
            self.reuse_objects.insert(entry_id, reuse);
        }
        let mut changed = false;
        for pending in ledger.pending_payloads() {
            let entry_id = pending.entry_id;
            let entry = &self.manifest.entries[entry_id as usize];
            let root_state = &self.save_ledger.roots[entry.root_id as usize];
            if matches!(
                root_state,
                RootSaveStateV2::Saved { .. } | RootSaveStateV2::FinalizeIntent { .. }
            ) && fs::try_exists(
                self.plan
                    .target_path_for_root(entry.root_id)
                    .ok_or(DestinationPlanErrorV2::InvalidEntryState)?,
            )
            .await?
            {
                continue;
            }
            let path = &self.entry_paths[entry_id as usize];
            if entry.kind == ManifestEntryKindV2::Directory {
                fs::create_dir_all(path).await?;
                continue;
            }
            let (hashes, stamp) = ledger.block_index(entry_id);
            let block = pending.block_bytes;
            let committed = pending.bytes.div_ceil(block);
            let indexed = receiver_blocks::supported(entry.plaintext_size, block)
                && hashes.len() as u64 >= committed
                && hashes.len() as u64 <= entry.plaintext_size.div_ceil(block);
            let has_suffix = hashes.len() as u64 > committed;
            let Some((mut file, metadata)) = self.open_staged(path, false).await? else {
                if pending.bytes > 0 || pending.complete_digest.is_some() || has_suffix {
                    ledger.rewind_payload(entry_id, 0, None)?;
                    changed = true;
                }
                continue;
            };
            // After an interrupted repair, preserve the old suffix only if we
            // can revalidate each block and the new peer can skip it.
            let extent = if indexed && repair_budget > 0 && has_suffix {
                (hashes.len() as u64 * block).min(entry.plaintext_size)
            } else {
                pending.bytes
            };
            let len = metadata.len();
            let mut keep = if len < extent {
                len / block * block
            } else {
                extent
            };
            if len > keep {
                file.set_len(keep).await?;
                file.sync_all().await?;
            }
            let count = keep.div_ceil(block);
            let mut repair = None;
            if indexed && count > 0 {
                let stamp = stamp.filter(|_| {
                    self.plan.storage_domain.stable_object_identity
                        && keep == pending.bytes
                        && !has_suffix
                });
                let mut verified = VerifiedBlocks::recover(
                    &mut file,
                    &hashes[..count as usize],
                    committed,
                    repair_budget,
                    stamp,
                    self.save_ledger.manifest_digest,
                    entry_id,
                )
                .await?;
                let scanned_len = keep;
                if verified.len() < count {
                    keep = verified.len() * block;
                    repair = verified.repair_bitmap(entry_id);
                } else if keep == pending.bytes
                    && pending.complete_digest.is_some()
                    && verified.digest() != pending.complete_digest
                {
                    keep = 0;
                }
                let retained = if let Some(map) = &repair {
                    repair_budget -= map.verified.len();
                    let last = map.last_verified().ok_or(ManifestV2DataError::BlockOrder)?;
                    ((last + 1) * block).min(entry.plaintext_size)
                } else {
                    keep
                };
                if retained != scanned_len {
                    verified.revision.check(&file.metadata().await?)?;
                    file.set_len(retained).await?;
                    file.sync_all().await?;
                    verified.revision = receiver_blocks::Revision::of(&file.metadata().await?);
                }
                if let Some(digest) = pending.complete_digest
                    && keep == pending.bytes
                {
                    self.record_verified(entry_id, digest, &verified.revision);
                } else if retained > 0 {
                    self.resumed_blocks.insert(entry_id, verified);
                }
            } else if let Some(expected) = pending.complete_digest
                && keep == pending.bytes
            {
                let revision = Revision::of(&file.metadata().await?);
                if hash_open_file(&mut file, pending.bytes).await? != Some(expected) {
                    keep = 0;
                    file.set_len(0).await?;
                    file.sync_all().await?;
                } else {
                    revision.check(&file.metadata().await?)?;
                    self.record_verified(entry_id, expected, &revision);
                }
            }
            if keep != pending.bytes || has_suffix {
                ledger.rewind_payload(entry_id, keep / block, repair)?;
                changed = true;
            }
        }
        if changed {
            store.save(ledger).await?;
        }
        Ok(())
    }

    fn record_verified(&mut self, id: u32, digest: ContentDigestV2, revision: &Revision) {
        self.verified_stamps.remove(&id);
        if self.plan.mode == DestinationModeV2::DirectSave
            && self.plan.storage_domain.stable_object_identity
            && let Some(stamp) = revision.stamp(self.save_ledger.manifest_digest, id, digest.0)
        {
            self.verified_stamps.insert(id, stamp);
        }
    }

    async fn open_staged(
        &self,
        path: &Path,
        create: bool,
    ) -> Result<Option<(fs::File, std::fs::Metadata)>, ManifestV2DataError> {
        let parent = path
            .parent()
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        if create {
            fs::create_dir_all(parent).await?;
        }
        match fs::canonicalize(parent).await {
            Ok(canonical) if canonical.starts_with(&self.plan.staging_directory) => {}
            Ok(_) => return Err(DestinationPlanErrorV2::InvalidEntryState.into()),
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        match open_private(path, create).await {
            Ok(opened) => Ok(Some(opened)),
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                Err(DestinationPlanErrorV2::InvalidEntryState.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn retire_staged_file(&mut self, entry_id: u32) -> Result<(), ManifestV2DataError> {
        self.verified_stamps.remove(&entry_id);
        self.payloads.remove(&entry_id);
        let path = &self.entry_paths[entry_id as usize];
        match fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    async fn try_open_reuse(
        &self,
        entry: &ManifestEntryV2,
        digest: ContentDigestV2,
    ) -> Result<Option<ReuseObject>, DestinationPlanErrorV2> {
        if !self.plan.storage_domain.stable_object_identity {
            return Ok(None);
        }
        let root = &self.manifest.roots[entry.root_id as usize];
        ReuseObject::verify(&self.plan.target_directory, root, entry, digest).await
    }

    /// Walk the already planned paths in parent-first order. Check both the
    /// expected children and the actual directory listings before publication.
    async fn verify_root(
        &self,
        root_id: u32,
        root_path: &Path,
        verified_entries: &[VerifiedEntryV2],
        check: RootCheck,
    ) -> Result<(), DestinationPlanErrorV2> {
        let staging_root = self.root_staging_path(root_id);
        let mut directories = Vec::new();
        let mut expected = HashSet::new();
        for entry in root_entries(&self.manifest, root_id) {
            let id = entry.entry_id;
            let relative = self.entry_paths[id as usize]
                .strip_prefix(&staging_root)
                .map_err(|_| DestinationPlanErrorV2::InvalidEntryState)?;
            let path = if relative.as_os_str().is_empty() {
                root_path.to_owned()
            } else {
                root_path.join(relative)
            };
            let metadata = fs::symlink_metadata(&path).await?;
            match entry.kind {
                ManifestEntryKindV2::Directory if metadata.is_dir() => {
                    directories.push(path.clone())
                }
                ManifestEntryKindV2::RegularFile
                    if metadata.is_file() && metadata.len() == entry.plaintext_size =>
                {
                    let digest = verified_entries[id as usize]
                        .final_digest
                        .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
                    let revision = Revision::of(&metadata);
                    let unchanged = check == RootCheck::Direct
                        && self.verified_stamps.get(&id).is_some_and(|stamp| {
                            revision.stamp(self.save_ledger.manifest_digest, id, digest.0)
                                == Some(*stamp)
                        });
                    if !unchanged {
                        #[cfg(test)]
                        self.finalization_rehash_bytes
                            .fetch_add(metadata.len(), Ordering::Relaxed);
                        let (mut file, opened) =
                            open_read_only(&path, check != RootCheck::Adoption).await?;
                        if revision != Revision::of(&opened)
                            || hash_open_file(&mut file, entry.plaintext_size).await?
                                != Some(digest)
                            || revision != Revision::of(&fs::symlink_metadata(&path).await?)
                        {
                            return Err(DestinationPlanErrorV2::LateCollision);
                        }
                    }
                    #[cfg(unix)]
                    if check != RootCheck::Adoption
                        && std::os::unix::fs::MetadataExt::nlink(&metadata) != 1
                    {
                        return Err(DestinationPlanErrorV2::LateCollision);
                    }
                }
                _ => return Err(DestinationPlanErrorV2::LateCollision),
            }
            if path != root_path && !expected.insert(path) {
                return Err(DestinationPlanErrorV2::InvalidEntryState);
            }
        }
        for directory in directories.into_iter().rev() {
            let mut children = fs::read_dir(&directory).await?;
            while let Some(child) = children.next_entry().await? {
                if !expected.remove(&child.path()) {
                    return Err(DestinationPlanErrorV2::LateCollision);
                }
            }
            #[cfg(unix)]
            if check != RootCheck::Adoption {
                fs::File::open(directory).await?.sync_all().await?;
            }
        }
        if !expected.is_empty() {
            return Err(DestinationPlanErrorV2::LateCollision);
        }
        Ok(())
    }

    async fn prepare_finalization_source(
        &self,
        root_id: u32,
        verified_entries: &[VerifiedEntryV2],
    ) -> Result<PathBuf, DestinationPlanErrorV2> {
        let source = self.root_staging_path(root_id);
        if self.plan.mode != DestinationModeV2::CopyAfterVerify {
            return Ok(source);
        }
        let destination_local = self.finalization_source_path(root_id);
        if fs::try_exists(&destination_local).await? {
            match self
                .verify_root(
                    root_id,
                    &destination_local,
                    verified_entries,
                    RootCheck::Copy,
                )
                .await
            {
                Ok(()) => return Ok(destination_local),
                Err(DestinationPlanErrorV2::LateCollision) | Err(DestinationPlanErrorV2::Io(_)) => {
                    remove_private_staging_path(&destination_local).await?;
                }
                Err(error) => return Err(error),
            }
        }

        let partial = destination_local.with_extension("partial");
        remove_private_staging_path(&partial).await?;
        copy_tree(&source, &partial).await?;
        self.verify_root(root_id, &partial, verified_entries, RootCheck::Copy)
            .await?;
        exclusive_rename(&partial, &destination_local)?;
        sync_rename_directories(&partial, &destination_local).await?;
        Ok(destination_local)
    }

    fn finalization_source_path(&self, root_id: u32) -> PathBuf {
        if self.plan.mode == DestinationModeV2::CopyAfterVerify {
            self.plan
                .target_directory
                .join(".envoix-staging-v2")
                .join(encode_job_id(self.plan.job_id))
                .join(format!("copy-root-{root_id}"))
        } else {
            self.root_staging_path(root_id)
        }
    }

    fn save_batch_len(&self, roots: &[ManifestRootV2]) -> usize {
        if self.plan.mode != DestinationModeV2::DirectSave {
            return 1;
        }
        let mut budget = MAX_SAVE_BATCH_BYTES;
        let mut count = 0;
        for root in roots.iter().take(MAX_SAVE_BATCH_ROOTS) {
            let entry = &self.manifest.entries[root.root_entry_id as usize];
            if entry.kind != ManifestEntryKindV2::RegularFile || entry.plaintext_size > budget {
                break;
            }
            budget -= entry.plaintext_size;
            count += 1;
        }
        count.max(1)
    }

    async fn commit_batch(
        &mut self,
        roots: &[ManifestRootV2],
        verified: &[VerifiedEntryV2],
    ) -> Result<(), ManifestV2DataError> {
        // All fresh direct intents must be durable before the first rename.
        // Interrupted batches use the same exact-adoption path as single roots.
        if roots.len() > 1 {
            let mut intents = self.save_ledger.clone();
            for root in roots {
                let state = &mut intents.roots[root.root_id as usize];
                if matches!(state, RootSaveStateV2::Pending)
                    && verified[root.root_entry_id as usize].completion_choice
                        == EntryCompletionChoiceV2::PayloadComplete
                {
                    let digest = root_content_digest(&self.manifest, verified, root.root_id)?;
                    let identity = object_identity(
                        &self.root_staging_path(root.root_id),
                        digest,
                        self.plan.storage_domain.stable_object_identity,
                    )
                    .await?;
                    *state = self.save_intent(root.root_id, identity)?;
                }
            }
            self.save_effect_ledger(intents).await?;
        }

        let mut completed = self.save_ledger.clone();
        let mut published_root = None;
        for root in roots {
            let index = root.root_id as usize;
            let entry = verified[root.root_entry_id as usize];
            if entry.completion_choice == EntryCompletionChoiceV2::ReuseChosen {
                let reuse = self
                    .reuse_objects
                    .get(&root.root_entry_id)
                    .ok_or(DestinationPlanErrorV2::ReusedObjectLost)?;
                // Public files stay writable outside Envoix. Reopen and hash
                // the live path even when the metadata appears unchanged.
                let live = self
                    .try_open_reuse(
                        &self.manifest.entries[root.root_entry_id as usize],
                        reuse.digest,
                    )
                    .await?;
                if entry.final_digest != Some(reuse.digest) || live.as_ref() != Some(reuse) {
                    return Err(DestinationPlanErrorV2::ReusedObjectLost.into());
                }
                completed.roots[index] = RootSaveStateV2::Saved {
                    result: SavedRootResultV2::ReusedExisting,
                    final_name: reuse.final_name.clone(),
                };
            } else if !matches!(
                completed.roots[index],
                RootSaveStateV2::Saved {
                    result: SavedRootResultV2::Saved,
                    ..
                }
            ) {
                self.finalize_verified_root(root.root_id, verified).await?;
                published_root = Some(root.root_id);
                completed.roots[index] = RootSaveStateV2::Saved {
                    result: SavedRootResultV2::Saved,
                    final_name: self.plan.root_plans[index].planned_name.clone(),
                };
            }
        }
        if let Some(root_id) = published_root {
            // A batch shares both parent directories. Flush them once, including
            // on adoption, before the ledger can report any successful rename.
            let final_path = self
                .plan
                .target_path_for_root(root_id)
                .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
            sync_rename_directories(&self.finalization_source_path(root_id), &final_path).await?;
        }
        self.save_effect_ledger(completed).await?;
        Ok(())
    }

    async fn finalize_verified_root(
        &mut self,
        root_id: u32,
        verified: &[VerifiedEntryV2],
    ) -> Result<(), ManifestV2DataError> {
        let digest = root_content_digest(&self.manifest, verified, root_id)?;
        let stable = self.plan.storage_domain.stable_object_identity;
        let final_path = self
            .plan
            .target_path_for_root(root_id)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        let previous = match &self.save_ledger.roots[root_id as usize] {
            RootSaveStateV2::Pending => None,
            RootSaveStateV2::FinalizeIntent {
                plan_revision,
                expected_object,
                ..
            } if *plan_revision < self.plan.plan_revision => {
                self.persist_new_save_intent(root_id, expected_object.clone())
                    .await?;
                Some(self.current_intent_object(root_id)?)
            }
            RootSaveStateV2::FinalizeIntent { .. } => Some(self.current_intent_object(root_id)?),
            RootSaveStateV2::Saved { .. } => {
                return Err(DestinationPlanErrorV2::InvalidEntryState.into());
            }
        };

        if fs::try_exists(&final_path).await? {
            // Only adopt the result of our own interrupted no-overwrite rename.
            // A surviving private source means someone else owns this name.
            if previous.is_none()
                || fs::try_exists(self.finalization_source_path(root_id)).await?
                || Some(object_identity(&final_path, digest, stable).await?) != previous
            {
                return Err(DestinationPlanErrorV2::DestinationContended.into());
            }
            return self
                .verify_root(root_id, &final_path, verified, RootCheck::Adoption)
                .await
                .map_err(final_name_error);
        }

        // A missing private root may have been received again. A damaged
        // destination-local copy can be rebuilt from the original staging.
        let source = self
            .prepare_finalization_source(root_id, verified)
            .await
            .map_err(staging_error)?;
        let current = object_identity(&source, digest, stable).await?;
        if previous.as_ref() != Some(&current) {
            self.persist_new_save_intent(root_id, current.clone())
                .await?;
        }
        if self.plan.mode == DestinationModeV2::DirectSave {
            self.verify_root(root_id, &source, verified, RootCheck::Direct)
                .await
                .map_err(staging_error)?;
        }
        if object_identity(&source, digest, stable).await? != current {
            return Err(DestinationPlanErrorV2::InvalidEntryState.into());
        }
        self.rename_reserved_root(root_id, &source)
            .await
            .map_err(final_name_error)
    }

    async fn rename_reserved_root(
        &self,
        root_id: u32,
        source: &Path,
    ) -> Result<(), DestinationPlanErrorV2> {
        let final_path = self
            .plan
            .target_path_for_root(root_id)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        if !fs::try_exists(&self.plan.reservations[root_id as usize]).await? {
            return Err(DestinationPlanErrorV2::ReservationLost);
        }
        match exclusive_rename(source, &final_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(DestinationPlanErrorV2::LateCollision)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn root_staging_path(&self, root_id: u32) -> PathBuf {
        self.plan.staging_directory.join(format!("root-{root_id}"))
    }

    async fn persist_new_save_intent(
        &mut self,
        root_id: u32,
        expected_object: ObjectIdentityV2,
    ) -> Result<(), DestinationPlanErrorV2> {
        let mut next = self.save_ledger.clone();
        next.roots[root_id as usize] = self.save_intent(root_id, expected_object)?;
        self.save_effect_ledger(next).await
    }

    fn save_intent(
        &self,
        root_id: u32,
        expected_object: ObjectIdentityV2,
    ) -> Result<RootSaveStateV2, DestinationPlanErrorV2> {
        let index = root_id as usize;
        let root_plan = self
            .plan
            .root_plans
            .get(index)
            .filter(|plan| plan.root_id == root_id)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        let reservation = self
            .plan
            .reservations
            .get(index)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?
            .clone();
        let mut idempotency_key = [0_u8; 16];
        getrandom::fill(&mut idempotency_key)
            .map_err(|_| std::io::Error::other("receiver entropy unavailable"))?;
        Ok(RootSaveStateV2::FinalizeIntent {
            expected_object,
            plan_revision: self.plan.plan_revision,
            planned_name: root_plan.planned_name.clone(),
            reservation,
            idempotency_key,
        })
    }

    fn current_intent_object(
        &self,
        root_id: u32,
    ) -> Result<ObjectIdentityV2, DestinationPlanErrorV2> {
        let index = root_id as usize;
        match self.save_ledger.roots.get(index) {
            Some(RootSaveStateV2::FinalizeIntent {
                expected_object,
                plan_revision,
                planned_name,
                reservation,
                idempotency_key,
            }) if *plan_revision == self.plan.plan_revision
                && planned_name == &self.plan.root_plans[index].planned_name
                && reservation == &self.plan.reservations[index]
                && *idempotency_key != [0; 16] =>
            {
                Ok(expected_object.clone())
            }
            _ => Err(DestinationPlanErrorV2::InvalidEntryState),
        }
    }

    async fn save_effect_ledger(
        &mut self,
        next: LocalSaveLedgerV2,
    ) -> Result<(), DestinationPlanErrorV2> {
        if next == self.save_ledger {
            return Ok(());
        }
        let parent = self
            .save_ledger_path
            .parent()
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        fs::create_dir_all(parent).await?;
        restrict_private_directory(parent).await?;
        let bytes = serde_json::to_vec(&next)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        crate::persistence_v2::save_snapshot(self.save_ledger_path.clone(), &bytes).await?;
        // Never let a failed disk write authorize a later in-process retry.
        self.save_ledger = next;
        #[cfg(test)]
        {
            self.save_ledger_writes.fetch_add(1, Ordering::Relaxed);
            self.save_ledger_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[async_trait]
impl ManifestV2PayloadSink for LocalDestinationProviderV2 {
    async fn begin_entry(
        &mut self,
        entry: &ManifestEntryV2,
        start: EntryStartV2,
        next_plaintext_block: u64,
    ) -> Result<(), ManifestV2DataError> {
        if entry.kind != ManifestEntryKindV2::RegularFile
            || self.manifest.entries.get(entry.entry_id as usize) != Some(entry)
            || start.entry_id != entry.entry_id
            || start.plaintext_block_bytes == 0
            || next_plaintext_block
                > entry
                    .plaintext_size
                    .div_ceil(u64::from(start.plaintext_block_bytes))
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState.into());
        }
        let path = self.entry_paths[entry.entry_id as usize].clone();
        let expected_bytes = next_plaintext_block
            .checked_mul(start.plaintext_block_bytes as u64)
            .ok_or(ManifestV2DataError::ArithmeticOverflow)?
            .min(entry.plaintext_size);
        let (mut file, metadata) = self
            .open_staged(&path, true)
            .await?
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        let resumed = self.resumed_blocks.remove(&entry.entry_id);
        if metadata.len() != expected_bytes
            && !resumed.as_ref().is_some_and(VerifiedBlocks::has_suffix)
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState.into());
        }
        let hasher = if let Some(blocks) = resumed {
            blocks.revision.check(&metadata)?;
            if blocks.len() != next_plaintext_block {
                return Err(DestinationPlanErrorV2::InvalidEntryState.into());
            }
            PayloadHash::Indexed(Box::new(blocks))
        } else if expected_bytes == 0
            && receiver_blocks::supported(
                entry.plaintext_size,
                u64::from(start.plaintext_block_bytes),
            )
        {
            PayloadHash::Indexed(Box::new(VerifiedBlocks::new(&metadata)))
        } else {
            let mut hasher = Box::new(blake3::Hasher::new());
            if expected_bytes > 0 {
                let mut remaining = expected_bytes;
                let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
                while remaining > 0 {
                    let length = remaining.min(buffer.len() as u64) as usize;
                    file.read_exact(&mut buffer[..length]).await?;
                    hasher.update(&buffer[..length]);
                    remaining -= length as u64;
                }
            }
            PayloadHash::Streaming(hasher, Revision::of(&metadata))
        };
        file.seek(std::io::SeekFrom::Start(expected_bytes)).await?;
        self.payloads.insert(
            entry.entry_id,
            OpenPayload {
                file,
                hasher,
                bytes: expected_bytes,
                fully_synced: false,
            },
        );
        Ok(())
    }

    async fn write_block(
        &mut self,
        entry: &ManifestEntryV2,
        block: &EntryBlockV2,
    ) -> Result<(), ManifestV2DataError> {
        let payload = self
            .payloads
            .get_mut(&entry.entry_id)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        if payload.bytes != block.plaintext_offset
            || block.plaintext_length as usize != block.encoded_bytes.len()
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState.into());
        }
        if let PayloadHash::Indexed(blocks) = &payload.hasher
            && (blocks.len() != block.block_index
                || block.encoded_bytes.is_empty()
                || block.plaintext_offset != blocks.len() * crate::block_tree::BLOCK
                || u64::from(block.plaintext_length)
                    != entry
                        .plaintext_size
                        .saturating_sub(payload.bytes)
                        .min(crate::block_tree::BLOCK))
        {
            return Err(ManifestV2DataError::BlockOrder);
        }
        if payload.bytes > 0 || matches!(payload.hasher, PayloadHash::Indexed(_)) {
            payload
                .hasher
                .revision()
                .check(&payload.file.metadata().await?)?;
        }
        let end = payload
            .bytes
            .checked_add(u64::from(block.plaintext_length))
            .ok_or(ManifestV2DataError::ArithmeticOverflow)?;
        payload.file.write_all(&block.encoded_bytes).await?;
        // Tokio can defer OS write errors until flush, even when sync succeeds.
        payload.file.flush().await?;
        // A final write can satisfy both the block and verification barriers.
        // Empty files and resumed suffixes still need the verification sync.
        if end == entry.plaintext_size {
            payload.file.sync_all().await?;
            payload.fully_synced = true;
        } else {
            payload.file.sync_data().await?;
            payload.fully_synced = false;
        }
        match &mut payload.hasher {
            PayloadHash::Streaming(hasher, revision) => {
                *revision = Revision::of(&payload.file.metadata().await?);
                hasher.update(&block.encoded_bytes);
            }
            PayloadHash::Indexed(blocks) => blocks.written(
                &block.encoded_bytes,
                &payload.file.metadata().await?,
                self.save_ledger.manifest_digest,
                entry.entry_id,
            ),
        }
        payload.bytes = end;
        if let PayloadHash::Indexed(blocks) = &payload.hasher {
            let next = (blocks.len() * crate::block_tree::BLOCK).min(entry.plaintext_size);
            if next != payload.bytes {
                payload.file.seek(std::io::SeekFrom::Start(next)).await?;
                payload.bytes = next;
            }
        }
        Ok(())
    }

    fn block_checkpoint(&self, entry_id: u32) -> Option<crate::ReceiverBlockCheckpointV2> {
        match &self.payloads.get(&entry_id)?.hasher {
            PayloadHash::Streaming(..) => None,
            PayloadHash::Indexed(blocks) => blocks.last,
        }
    }

    async fn try_choose_reuse(
        &mut self,
        entry: &ManifestEntryV2,
        digest: ContentDigestV2,
    ) -> Result<bool, ManifestV2DataError> {
        let Some(reuse) = self.try_open_reuse(entry, digest).await? else {
            return Ok(false);
        };
        self.retire_staged_file(entry.entry_id).await?;
        self.reuse_objects.insert(entry.entry_id, reuse);
        Ok(true)
    }

    async fn verify_payload(
        &mut self,
        entry: &ManifestEntryV2,
        final_digest: ContentDigestV2,
    ) -> Result<(), ManifestV2DataError> {
        let payload = self
            .payloads
            .get_mut(&entry.entry_id)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        if !payload.fully_synced {
            payload.file.sync_all().await?;
        }
        let metadata = payload.file.metadata().await?;
        payload.hasher.revision().check(&metadata)?;
        let digest = match &payload.hasher {
            PayloadHash::Streaming(hasher, _) => {
                Some(ContentDigestV2(*hasher.finalize().as_bytes()))
            }
            PayloadHash::Indexed(blocks) => blocks.digest(),
        };
        if payload.bytes != entry.plaintext_size
            || metadata.len() != entry.plaintext_size
            || digest != Some(final_digest)
        {
            return Err(ManifestV2DataError::FinalMismatch);
        }
        self.record_verified(entry.entry_id, final_digest, &Revision::of(&metadata));
        self.payloads.remove(&entry.entry_id);
        Ok(())
    }

    async fn stage_directory(
        &mut self,
        entry: &ManifestEntryV2,
    ) -> Result<(), ManifestV2DataError> {
        let path = &self.entry_paths[entry.entry_id as usize];
        fs::create_dir_all(path).await?;
        Ok(())
    }

    async fn commit_job(
        &mut self,
        manifest: &ManifestV2,
        verified_entries: &[VerifiedEntryV2],
    ) -> Result<Vec<SavedEntryV2>, ManifestV2DataError> {
        if manifest != &self.manifest
            || verified_entries.len() != manifest.entries.len()
            || manifest
                .entries
                .iter()
                .zip(verified_entries)
                .any(|(entry, verified)| {
                    entry.entry_id != verified.entry_id
                        || verified.final_digest.is_some()
                            != (entry.kind == ManifestEntryKindV2::RegularFile)
                        || verified.completion_choice == EntryCompletionChoiceV2::ReuseChosen
                            && (entry.parent_entry_id.is_some()
                                || entry.kind != ManifestEntryKindV2::RegularFile)
                })
        {
            return Err(DestinationPlanErrorV2::InvalidEntryState.into());
        }
        self.payloads.clear();
        let mut roots = manifest.roots.as_slice();
        while !roots.is_empty() {
            let (batch, remaining) = roots.split_at(self.save_batch_len(roots));
            self.commit_batch(batch, verified_entries).await?;
            roots = remaining;
        }
        let mut results = Vec::with_capacity(manifest.entries.len());
        for (entry, verified) in manifest.entries.iter().zip(verified_entries) {
            let result = if verified.completion_choice == EntryCompletionChoiceV2::ReuseChosen {
                EntryResultKindV2::ReusedExisting
            } else {
                EntryResultKindV2::Saved
            };
            let root = &manifest.roots[entry.root_id as usize];
            let override_name = if entry.entry_id == root.root_entry_id {
                match &self.save_ledger.roots[root.root_id as usize] {
                    RootSaveStateV2::Saved { final_name, .. } => {
                        (final_name != &entry.component).then(|| final_name.clone())
                    }
                    _ => return Err(DestinationPlanErrorV2::InvalidEntryState.into()),
                }
            } else {
                self.entry_overrides[entry.entry_id as usize].clone()
            };
            results.push(SavedEntryV2 {
                entry_id: entry.entry_id,
                result,
                final_component_override: override_name,
            });
        }
        for reservation in &self.plan.reservations {
            match fs::remove_file(reservation).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(results)
    }

    async fn retire_payload(&mut self, entry: &ManifestEntryV2) -> Result<(), ManifestV2DataError> {
        self.retire_staged_file(entry.entry_id).await
    }
}

fn staging_error(error: DestinationPlanErrorV2) -> ManifestV2DataError {
    match error {
        DestinationPlanErrorV2::LateCollision => ManifestV2DataError::FinalMismatch,
        other => other.into(),
    }
}

fn final_name_error(error: DestinationPlanErrorV2) -> ManifestV2DataError {
    match error {
        DestinationPlanErrorV2::LateCollision => {
            DestinationPlanErrorV2::DestinationContended.into()
        }
        other => other.into(),
    }
}

// Verified public files consume neither a new staging allocation nor a
// destination copy. Callers supply distinct IDs from the sorted plan or map.
fn payload_allocation<'a>(
    manifest: &ManifestV2,
    verified_reuse: impl IntoIterator<Item = &'a u32>,
) -> Result<u64, DestinationPlanErrorV2> {
    verified_reuse
        .into_iter()
        .try_fold(manifest.totals.total_plaintext_bytes, |total, &id| {
            let entry = manifest
                .entries
                .get(id as usize)
                .filter(|entry| entry.entry_id == id)
                .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
            total
                .checked_sub(entry.plaintext_size)
                .ok_or(DestinationPlanErrorV2::InvalidEntryState)
        })
}

fn validate_space(
    plaintext: u64,
    request: &DestinationRequestV2,
    mode: DestinationModeV2,
    copy_staging_same_domain: bool,
    retained: u64,
) -> Result<(), DestinationPlanErrorV2> {
    let remaining = plaintext
        .checked_sub(retained)
        .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
    let target = match mode {
        DestinationModeV2::DirectSave => remaining,
        DestinationModeV2::CopyAfterVerify if copy_staging_same_domain => plaintext
            .checked_add(remaining)
            .ok_or(DestinationPlanErrorV2::SpaceOverflow)?,
        DestinationModeV2::CopyAfterVerify => plaintext,
    };
    require_capacity(request.target_allocatable_bytes, target)?;
    if mode == DestinationModeV2::CopyAfterVerify && !copy_staging_same_domain {
        require_capacity(request.staging_allocatable_bytes, remaining)?;
    }
    Ok(())
}

fn require_capacity(available: Option<u64>, allocation: u64) -> Result<(), DestinationPlanErrorV2> {
    let required = allocation
        .checked_add(POST_SAVE_RESERVE_BYTES)
        .ok_or(DestinationPlanErrorV2::SpaceOverflow)?;
    let available = available.ok_or(DestinationPlanErrorV2::UnknownCapacity)?;
    if available < required {
        return Err(DestinationPlanErrorV2::InsufficientSpace {
            required,
            available,
        });
    }
    Ok(())
}

fn build_entry_paths(
    plan: &DestinationWritePlanV2,
    manifest: &ManifestV2,
) -> Result<(Vec<PathBuf>, Vec<Option<String>>), DestinationPlanErrorV2> {
    let mut paths = Vec::with_capacity(manifest.entries.len());
    let mut overrides = Vec::with_capacity(manifest.entries.len());
    let mut occupied: BTreeMap<u32, HashMap<String, u32>> = BTreeMap::new();
    for entry in &manifest.entries {
        let root = &manifest.roots[entry.root_id as usize];
        if entry.entry_id == root.root_entry_id {
            paths.push(
                plan.staging_directory
                    .join(format!("root-{}", root.root_id)),
            );
            overrides.push(
                (plan.root_plans[root.root_id as usize].planned_name != root.requested_name)
                    .then(|| plan.root_plans[root.root_id as usize].planned_name.clone()),
            );
            continue;
        }
        let parent_id = entry
            .parent_entry_id
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        let parent = paths
            .get(parent_id as usize)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        let safe = provider_safe_component(&entry.component);
        let siblings = occupied.entry(parent_id).or_default();
        let final_name = allocate_in_memory_name(
            &safe,
            entry.kind == ManifestEntryKindV2::RegularFile,
            siblings,
            name_equivalence_key,
        )?;
        paths.push(parent.join(&final_name));
        overrides.push((final_name != entry.component).then_some(final_name));
    }
    Ok((paths, overrides))
}

async fn destination_names(directory: &Path) -> Result<HashSet<String>, std::io::Error> {
    let mut names = HashSet::new();
    let mut entries = fs::read_dir(directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        if let Some(name) = entry.file_name().to_str() {
            names.insert(name_equivalence_key(name));
        }
    }
    Ok(names)
}

async fn discover_known_reuse_entries(
    offer: &ManifestOfferV2,
    target_directory: &Path,
    stable_object_identity: bool,
    planned: Option<&[u32]>,
) -> Result<Vec<u32>, DestinationPlanErrorV2> {
    if !stable_object_identity {
        return Ok(Vec::new());
    }
    let mut reusable = Vec::new();
    for root in &offer.manifest.roots {
        if planned.is_some_and(|ids| ids.binary_search(&root.root_entry_id).is_err()) {
            continue;
        }
        let entry = &offer.manifest.entries[root.root_entry_id as usize];
        let envoix_protocol::manifest_v2::EntryContentDigestV2::Known(expected_digest) =
            entry.content_digest
        else {
            continue;
        };
        if ReuseObject::verify(target_directory, root, entry, expected_digest)
            .await?
            .is_some()
        {
            reusable.push(entry.entry_id);
        }
    }
    Ok(reusable)
}

async fn reserve_keep_both_name(
    reservation_directory: &Path,
    base: &str,
    preserve_extension: bool,
    occupied: &mut HashSet<String>,
    job_id: JobIdV2,
    root_id: u32,
) -> Result<(String, PathBuf), DestinationPlanErrorV2> {
    for suffix in 0_u32..10_000 {
        let candidate = if suffix == 0 {
            base.to_owned()
        } else {
            component_with_suffix(base, suffix, preserve_extension)
        };
        let key = name_equivalence_key(&candidate);
        if occupied.contains(&key) {
            continue;
        }
        let reservation_key = blake3::hash(key.as_bytes()).to_hex().to_string();
        let reservation = reservation_directory.join(format!("{reservation_key}.reservation"));
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&reservation)
            .await
        {
            Ok(mut file) => {
                file.write_all(format!("{}:{root_id}", encode_job_id(job_id)).as_bytes())
                    .await?;
                file.flush().await?;
                file.sync_all().await?;
                occupied.insert(key);
                return Ok((candidate, reservation));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(DestinationPlanErrorV2::NameExhausted)
}

async fn reserve_exact_name(
    reservation_directory: &Path,
    planned_name: &str,
    occupied: &mut HashSet<String>,
    job_id: JobIdV2,
    root_id: u32,
) -> Result<PathBuf, DestinationPlanErrorV2> {
    let key = name_equivalence_key(planned_name);
    if occupied.contains(&key) {
        return Err(DestinationPlanErrorV2::DestinationContended);
    }
    let reservation_key = blake3::hash(key.as_bytes()).to_hex().to_string();
    let reservation = reservation_directory.join(format!("{reservation_key}.reservation"));
    let mut file = match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&reservation)
        .await
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(DestinationPlanErrorV2::DestinationContended);
        }
        Err(error) => return Err(error.into()),
    };
    file.write_all(format!("{}:{root_id}", encode_job_id(job_id)).as_bytes())
        .await?;
    file.flush().await?;
    file.sync_all().await?;
    occupied.insert(key);
    Ok(reservation)
}

fn validate_preplanned_roots(
    manifest: &ManifestV2,
    roots: &[RootPlanV2],
) -> Result<(), DestinationPlanErrorV2> {
    let mut names = HashSet::new();
    if roots.len() != manifest.roots.len()
        || roots.iter().enumerate().any(|(index, root)| {
            root.root_id != index as u32
                || root.planned_name.is_empty()
                || provider_safe_component(&root.planned_name) != root.planned_name
                || !names.insert(name_equivalence_key(&root.planned_name))
        })
    {
        return Err(DestinationPlanErrorV2::InvalidEntryState);
    }
    Ok(())
}

pub(crate) fn portable_entry_names(
    manifest: &ManifestV2,
) -> Result<Vec<String>, DestinationPlanErrorV2> {
    let mut occupied = HashMap::new();
    manifest
        .entries
        .iter()
        .map(|entry| {
            let siblings = occupied.entry(entry.parent_entry_id).or_default();
            allocate_in_memory_name(
                &portable_component(&entry.component),
                entry.kind == ManifestEntryKindV2::RegularFile,
                siblings,
                str::to_lowercase,
            )
        })
        .collect()
}

fn allocate_in_memory_name(
    base: &str,
    preserve_extension: bool,
    occupied: &mut HashMap<String, u32>,
    key: fn(&str) -> String,
) -> Result<String, DestinationPlanErrorV2> {
    // A provider can supply hundreds of identically named roots. Remember
    // the first untried suffix rather than rescanning the previous names.
    let base_key = key(base);
    let Some(&start) = occupied.get(&base_key) else {
        occupied.insert(base_key, 1);
        return Ok(base.to_owned());
    };
    for suffix in start..MAX_MANIFEST_V2_ENTRIES as u32 {
        let candidate = component_with_suffix(base, suffix, preserve_extension);
        if let std::collections::hash_map::Entry::Vacant(slot) = occupied.entry(key(&candidate)) {
            slot.insert(1);
            occupied.insert(base_key, suffix + 1);
            return Ok(candidate);
        }
    }
    Err(DestinationPlanErrorV2::NameExhausted)
}

fn provider_safe_component(component: &str) -> String {
    if cfg!(target_os = "windows") {
        portable_component(component)
    } else {
        component.to_owned()
    }
}

// Archive recipients can extract on Windows regardless of the sender OS.
fn portable_component(component: &str) -> String {
    let mut value = component
        .chars()
        .map(|character| {
            if matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            ) {
                '_'
            } else {
                character
            }
        })
        .collect::<String>();
    while value.ends_with([' ', '.']) {
        value.pop();
    }
    let stem = value
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    {
        value.insert(0, '_');
        value.truncate(value.floor_char_boundary(MAX_MANIFEST_V2_COMPONENT_BYTES));
        while value.ends_with([' ', '.']) {
            value.pop();
        }
    }
    if value.is_empty() { "_".into() } else { value }
}

fn component_with_suffix(base: &str, suffix: u32, preserve_extension: bool) -> String {
    let suffix = format!(" ({suffix})");
    let extension_offset = preserve_extension
        .then(|| base.rfind('.'))
        .flatten()
        .filter(|offset| *offset > 0);
    let (stem, extension) = extension_offset
        .map(|offset| base.split_at(offset))
        .filter(|(_, extension)| extension.len() + suffix.len() <= MAX_MANIFEST_V2_COMPONENT_BYTES)
        .unwrap_or((base, ""));
    let maximum_stem_bytes =
        MAX_MANIFEST_V2_COMPONENT_BYTES.saturating_sub(suffix.len() + extension.len());
    let end = stem.floor_char_boundary(maximum_stem_bytes);
    format!("{}{}{}", &stem[..end], suffix, extension)
}

fn name_equivalence_key(component: &str) -> String {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        component.to_lowercase()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        component.to_owned()
    }
}

async fn hash_open_file(
    file: &mut fs::File,
    size: u64,
) -> Result<Option<ContentDigestV2>, std::io::Error> {
    file.rewind().await?;
    crate::local_file::hash_exact(file, size).await
}

// Manifest validation guarantees a dense depth-first traversal per root.
fn root_entries(manifest: &ManifestV2, root_id: u32) -> &[ManifestEntryV2] {
    let index = root_id as usize;
    let start = manifest.roots[index].root_entry_id as usize;
    let end = manifest
        .roots
        .get(index + 1)
        .map_or(manifest.entries.len(), |root| root.root_entry_id as usize);
    &manifest.entries[start..end]
}

fn root_content_digest(
    manifest: &ManifestV2,
    verified_entries: &[VerifiedEntryV2],
    root_id: u32,
) -> Result<ContentDigestV2, DestinationPlanErrorV2> {
    let mut hasher = blake3::Hasher::new_derive_key("envoix/manifest/v2/root-content");
    for entry in root_entries(manifest, root_id) {
        let verified = verified_entries
            .get(entry.entry_id as usize)
            .filter(|verified| verified.entry_id == entry.entry_id)
            .ok_or(DestinationPlanErrorV2::InvalidEntryState)?;
        hasher.update(&entry.entry_id.to_be_bytes());
        hasher.update(&[entry.kind as u8]);
        hasher.update(&entry.plaintext_size.to_be_bytes());
        match verified.final_digest {
            Some(digest) => {
                hasher.update(&[1]);
                hasher.update(&digest.0);
            }
            None => {
                hasher.update(&[0]);
            }
        }
    }
    Ok(ContentDigestV2(*hasher.finalize().as_bytes()))
}

async fn object_identity(
    path: &Path,
    exact_content: ContentDigestV2,
    stable_object_identity: bool,
) -> Result<ObjectIdentityV2, DestinationPlanErrorV2> {
    let metadata = fs::symlink_metadata(path).await?;
    if metadata.file_type().is_symlink() {
        return Err(DestinationPlanErrorV2::InvalidEntryState);
    }
    if !stable_object_identity {
        return Ok(ObjectIdentityV2::ExactContent {
            root_digest: exact_content,
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(ObjectIdentityV2::Stable {
            volume: metadata.dev(),
            object: metadata.ino(),
        })
    }
    #[cfg(target_os = "windows")]
    {
        // `Metadata::volume_serial_number` and `file_index` are still unstable
        // (rust-lang/rust#63010), so a stable-toolchain Windows build cannot
        // read a volume/object pair. This is the same fallback the function
        // already takes whenever that pair is unavailable.
        Ok(ObjectIdentityV2::ExactContent {
            root_digest: exact_content,
        })
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        Ok(ObjectIdentityV2::ExactContent {
            root_digest: exact_content,
        })
    }
}

async fn copy_tree(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    let metadata = fs::symlink_metadata(source).await?;
    if metadata.is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::copy(source, destination).await?;
        let file = fs::OpenOptions::new().write(true).open(destination).await?;
        file.sync_all().await?;
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "expected regular staging root",
        ));
    }
    fs::create_dir_all(destination).await?;
    let mut pending = vec![(source.to_path_buf(), destination.to_path_buf())];
    while let Some((from, to)) = pending.pop() {
        let mut entries = fs::read_dir(&from).await?;
        while let Some(entry) = entries.next_entry().await? {
            let target = to.join(entry.file_name());
            let metadata = entry.metadata().await?;
            if metadata.is_dir() {
                fs::create_dir(&target).await?;
                pending.push((entry.path(), target));
            } else if metadata.is_file() {
                fs::copy(entry.path(), &target).await?;
                let file = fs::OpenOptions::new().write(true).open(target).await?;
                file.sync_all().await?;
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "staging tree contains an unsupported object",
                ));
            }
        }
    }
    Ok(())
}

async fn remove_private_staging_path(path: &Path) -> Result<(), std::io::Error> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path).await
        }
        Ok(_) => fs::remove_file(path).await,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn sync_rename_directories(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        let source_parent = source.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "rename source has no parent directory",
            )
        })?;
        let destination_parent = destination.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "rename destination has no parent directory",
            )
        })?;
        fs::File::open(source_parent).await?.sync_all().await?;
        if source_parent != destination_parent {
            fs::File::open(destination_parent).await?.sync_all().await?;
        }
    }
    #[cfg(not(unix))]
    let _ = (source, destination);
    Ok(())
}

async fn restrict_private_directory(path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

async fn exclusive_rename_probe(directory: &Path) -> Result<bool, std::io::Error> {
    let token = format!(
        "{}-{}",
        std::process::id(),
        NEXT_RENAME_PROBE.fetch_add(1, Ordering::Relaxed)
    );
    let source = directory.join(format!(".envoix-rename-probe-{token}.source"));
    let target = directory.join(format!(".envoix-rename-probe-{token}.target"));
    let _ = fs::remove_file(&source).await;
    let _ = fs::remove_file(&target).await;
    fs::write(&source, b"source").await?;
    fs::write(&target, b"target").await?;
    let collision_safe = exclusive_rename(&source, &target)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists);
    let source_retained = fs::try_exists(&source).await?;
    let target_unchanged = fs::read(&target).await? == b"target";
    fs::remove_file(&target).await?;
    let success = exclusive_rename(&source, &target).is_ok();
    let _ = fs::remove_file(&source).await;
    let _ = fs::remove_file(&target).await;
    Ok(collision_safe && source_retained && target_unchanged && success)
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
))]
const fn exclusive_rename_supported() -> bool {
    true
}

#[cfg(test)]
#[path = "destination_v2_tests.rs"]
mod tests;

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
)))]
const fn exclusive_rename_supported() -> bool {
    false
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn exclusive_rename(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::ffi::OsStrExt;
    const RENAME_EXCL: u32 = 0x0000_0004;
    unsafe extern "C" {
        fn renamex_np(
            from: *const std::ffi::c_char,
            to: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: both pointers reference live NUL-terminated path buffers for the
    // duration of the synchronous Darwin syscall; no Rust memory is aliased.
    let result = unsafe { renamex_np(source.as_ptr(), destination.as_ptr(), RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "android")]
fn exclusive_rename(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    use std::os::raw::c_long;
    use std::os::unix::ffi::OsStrExt;

    const AT_FDCWD: i32 = -100;
    const RENAME_NOREPLACE: u32 = 1;
    #[cfg(target_arch = "aarch64")]
    const SYS_RENAMEAT2: c_long = 276;
    #[cfg(target_arch = "x86_64")]
    const SYS_RENAMEAT2: c_long = 316;
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    const SYS_RENAMEAT2: c_long = -1;

    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }

    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: Android API 29 does not export the renameat2 libc wrapper, so
    // the supported Android ABIs invoke the kernel syscall directly. Both
    // pointers are live NUL-terminated paths for this synchronous call.
    let result = unsafe {
        syscall(
            SYS_RENAMEAT2,
            AT_FDCWD,
            source.as_ptr(),
            AT_FDCWD,
            destination.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn exclusive_rename(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::ffi::OsStrExt;
    const AT_FDCWD: i32 = -100;
    const RENAME_NOREPLACE: u32 = 1;
    unsafe extern "C" {
        fn renameat2(
            olddirfd: i32,
            oldpath: *const std::ffi::c_char,
            newdirfd: i32,
            newpath: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: both pointers reference live NUL-terminated path buffers for the
    // duration of the synchronous Linux syscall; descriptors are AT_FDCWD.
    let result = unsafe {
        renameat2(
            AT_FDCWD,
            source.as_ptr(),
            AT_FDCWD,
            destination.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "windows")]
fn exclusive_rename(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // SAFETY: both pointers reference live NUL-terminated UTF-16 buffers for
    // the duration of the synchronous Win32 call; replace-existing is absent.
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    };
    if result != 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(80) | Some(183)) {
            Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
        } else {
            Err(error)
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
)))]
fn exclusive_rename(_source: &Path, _destination: &Path) -> Result<(), std::io::Error> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "exclusive rename is unavailable",
    ))
}

async fn local_storage_domain(
    target_directory: &Path,
    stable_object_identity: bool,
) -> Result<StorageDomainIdentityV2, std::io::Error> {
    let canonical = fs::canonicalize(target_directory).await?;
    #[cfg(unix)]
    let opaque_volume_id = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&canonical).await?.dev().to_string()
    };
    #[cfg(target_os = "windows")]
    let opaque_volume_id = windows_volume_guid(&canonical)?;
    #[cfg(not(any(unix, target_os = "windows")))]
    let opaque_volume_id = canonical
        .components()
        .next()
        .map(|component| format!("{component:?}"))
        .unwrap_or_default();
    Ok(StorageDomainIdentityV2 {
        provider: "local_path".into(),
        opaque_volume_id,
        stable_object_identity,
    })
}

#[cfg(target_os = "windows")]
fn windows_volume_guid(path: &Path) -> Result<String, std::io::Error> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    unsafe extern "system" {
        fn GetVolumePathNameW(file_name: *const u16, volume_path: *mut u16, length: u32) -> i32;
        fn GetVolumeNameForVolumeMountPointW(
            volume_path: *const u16,
            volume_name: *mut u16,
            length: u32,
        ) -> i32;
    }
    let path = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut volume_path = vec![0_u16; 1024];
    // SAFETY: all pointers reference live, writable NUL-terminated UTF-16
    // buffers with the exact capacities passed to Win32.
    if unsafe {
        GetVolumePathNameW(
            path.as_ptr(),
            volume_path.as_mut_ptr(),
            volume_path.len() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let mut volume_name = vec![0_u16; 1024];
    // SAFETY: volume_path was initialized by Win32 above and both buffers stay
    // live for this synchronous call.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(
            volume_path.as_ptr(),
            volume_name.as_mut_ptr(),
            volume_name.len() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let length = volume_name
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(volume_name.len());
    Ok(std::ffi::OsString::from_wide(&volume_name[..length])
        .to_string_lossy()
        .into_owned())
}

async fn same_storage_domain(left: &Path, right: &Path) -> Result<bool, std::io::Error> {
    Ok(local_storage_domain(left, false).await?.opaque_volume_id
        == local_storage_domain(right, false).await?.opaque_volume_id)
}

fn encode_job_id(job_id: JobIdV2) -> String {
    job_id.0.iter().map(|byte| format!("{byte:02x}")).collect()
}
