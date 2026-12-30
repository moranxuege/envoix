//! Native Manifest-v2 session facade.
//!
//! The bridge exposes one canonical job/session path for every source shape.
//! Receiver metadata is returned before destination approval and payload.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use envoix_client::api::{
    AuthenticationHandler, AuthenticationOutcome, DestinationDecisionV2, DestinationRequestV2,
    EventSink, InvitationConsumption, InvitationLease, PairingConfig, PeerSource,
    PendingManifestV2Receive, PendingNativeManifestV2Receive, SessionError, TransferCancelToken,
    TransferDirection as CoreTransferDirection, TransferEvent, TransferStage, acquire_invitation,
    acquire_remembered_credential, acquire_shared_token, parse_broker_addr,
    receive_manifest_v2_offer_enable_mdns, receive_manifest_v2_offer_over_datagram_transport,
    receive_manifest_v2_offer_over_native_transport, receive_manifest_v2_offer_via_remembered,
    receive_manifest_v2_offer_via_room_hybrid_with_authentication,
    receive_manifest_v2_offer_via_room_with_authentication,
    receive_manifest_v2_offer_with_bound_peer, send_manifest_v2_enable_mdns,
    send_manifest_v2_manual, send_manifest_v2_over_datagram_transport,
    send_manifest_v2_over_native_transport, send_manifest_v2_via_remembered,
    send_manifest_v2_via_room_hybrid_with_authentication,
    send_manifest_v2_via_room_with_authentication,
};
use envoix_client::failure::project_session_failure;
use envoix_client::model::{
    FailureCategory as AppFailureCategory, FailureCode as AppFailureCode,
    FailureOrigin as AppFailureOrigin, FailureOutcome as AppFailureOutcome,
    FailurePhase as AppFailurePhase, FailureSessionDisposition as AppFailureSessionDisposition,
    RecoveryAction as AppRecoveryAction, RememberedAttemptOutcome, RememberedGenerationRole,
    TransferDirection as AppTransferDirection, remembered_generation_attempts,
};
use envoix_types::{DataPath, PairingStep};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::{
    EnvoixError, EnvoixRuntimeSettings, FfiConnectionPathEvent, FfiConnectionPathEventKind,
    FfiDataPathKind, FfiFailureCategory, FfiFailureCode, FfiFailureOrigin, FfiFailureOutcome,
    FfiFailurePhase, FfiFailureSessionDisposition, FfiManifestV2Phase, FfiNativeDatagramTransport,
    FfiNativeDuplexTransport, FfiPathPolicy, FfiPlatformReceiveDestinationV2, FfiRecoveryAction,
    FfiRememberedCredentialVault, FfiTransferDirection, FfiTransferFailure, FfiTransferJobV2,
    FfiTransferMode, FfiTransferRequest, FfiTransferStage, FfiTransferStageTiming,
    ManifestV2PlatformDestination, TransferObserver, build_client_for_request,
    core_datagram_transport, core_native_transport, on_ffi_runtime, op_err,
    peer_sources_for_request, prepare_platform_destination, spawn_on_ffi_runtime,
    transfer_options_for_request,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum FfiManifestEntryKindV2 {
    File,
    Directory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum FfiDestinationDecisionV2 {
    SaveDirectly,
    CopyAfterVerify,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct FfiManifestOfferSummaryV2 {
    pub job_id: String,
    pub generation: u32,
    pub selection_revision: u64,
    pub root_count: u32,
    pub file_count: u32,
    pub directory_count: u32,
    pub total_plaintext_bytes: u64,
    pub exceptional_offer: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct FfiManifestOfferEntryV2 {
    pub entry_id: u32,
    pub root_id: u32,
    pub parent_entry_id: Option<u32>,
    pub name: String,
    pub kind: FfiManifestEntryKindV2,
    pub plaintext_size: u64,
    pub digest_known: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct FfiManifestOfferPageV2 {
    pub entries: Vec<FfiManifestOfferEntryV2>,
    pub next_offset: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct FfiManifestV2Completion {
    pub job_id: String,
    pub entry_count: u32,
    pub total_plaintext_bytes: u64,
    pub delivery_proof_digest: Vec<u8>,
    /// Receiver-only final root paths. Sender completions keep this empty.
    pub saved_paths: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct FfiPlatformManifestV2Completion {
    pub transfer: FfiManifestV2Completion,
    pub saved_roots: Vec<super::FfiDestinationSavedRootV2>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum FfiSelectedDataPath {
    Unknown,
    WifiAware,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct FfiNativeManifestV2Completion {
    pub transfer: FfiManifestV2Completion,
    pub selected_path: FfiSelectedDataPath,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct FfiDestinationRequestV2 {
    pub target_directory: String,
    pub copy_staging_directory: Option<String>,
    pub decision: FfiDestinationDecisionV2,
    pub target_allocatable_bytes: Option<u64>,
    pub staging_allocatable_bytes: Option<u64>,
    pub stable_object_identity: bool,
    pub exceptional_transfer_approved: bool,
}

#[derive(uniffi::Object)]
pub struct FfiManifestV2Cancellation {
    token: TransferCancelToken,
}

#[uniffi::export]
impl FfiManifestV2Cancellation {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            token: TransferCancelToken::new(),
        })
    }

    pub fn cancel(&self) {
        self.token.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
}

#[derive(uniffi::Object)]
pub struct FfiPendingManifestV2Receive {
    pending: Mutex<Option<CorePendingManifestV2Receive>>,
    summary: FfiManifestOfferSummaryV2,
    entries: Vec<FfiManifestOfferEntryV2>,
    state_directory: PathBuf,
    cancellation: Arc<FfiManifestV2Cancellation>,
    selected_path: FfiSelectedDataPath,
}

enum CorePendingManifestV2Receive {
    Iroh(Box<PendingManifestV2Receive>),
    Native(Box<PendingNativeManifestV2Receive>),
}

enum FfiPlatformManifestTransport {
    Datagram {
        transport: Arc<dyn FfiNativeDatagramTransport>,
        maximum_datagram_size: u32,
    },
    Stream(Arc<dyn FfiNativeDuplexTransport>),
}

impl CorePendingManifestV2Receive {
    fn offer(&self) -> &envoix_protocol::manifest_v2::ManifestOfferV2 {
        match self {
            Self::Iroh(pending) => pending.offer(),
            Self::Native(pending) => pending.offer(),
        }
    }

    async fn receive(
        self,
        destination: DestinationRequestV2,
        state_directory: PathBuf,
        cancellation: &TransferCancelToken,
    ) -> Result<envoix_client::api::ReceiverManifestV2SessionSummary, SessionError> {
        match self {
            Self::Iroh(pending) => {
                pending
                    .receive(destination, state_directory, cancellation)
                    .await
            }
            Self::Native(pending) => {
                pending
                    .receive(destination, state_directory, cancellation)
                    .await
            }
        }
    }

    async fn receive_with_result_gate(
        self,
        destination: DestinationRequestV2,
        state_directory: PathBuf,
        result_gate: &dyn envoix_client::api::ManifestV2ResultGate,
        cancellation: &TransferCancelToken,
    ) -> Result<envoix_client::api::ReceiverManifestV2SessionSummary, SessionError> {
        match self {
            Self::Iroh(pending) => {
                pending
                    .receive_with_result_gate(
                        destination,
                        state_directory,
                        result_gate,
                        cancellation,
                    )
                    .await
            }
            Self::Native(pending) => {
                pending
                    .receive_with_result_gate(
                        destination,
                        state_directory,
                        result_gate,
                        cancellation,
                    )
                    .await
            }
        }
    }

    async fn close_with_failure(self) {
        match self {
            Self::Iroh(pending) => pending.close_with_failure().await,
            Self::Native(pending) => pending.close_with_failure().await,
        }
    }
}

#[uniffi::export]
impl FfiPendingManifestV2Receive {
    pub fn summary(&self) -> FfiManifestOfferSummaryV2 {
        self.summary.clone()
    }

    pub fn selected_path(&self) -> FfiSelectedDataPath {
        self.selected_path
    }

    /// Bounded projection for native large-tree UIs.
    pub fn list_entries(&self, offset: u32, limit: u32) -> FfiManifestOfferPageV2 {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.entries.len());
        let limit = usize::try_from(limit).unwrap_or(usize::MAX).clamp(1, 512);
        let end = start.saturating_add(limit).min(self.entries.len());
        FfiManifestOfferPageV2 {
            entries: self.entries[start..end].to_vec(),
            next_offset: (end < self.entries.len()).then(|| u32::try_from(end).unwrap_or(u32::MAX)),
        }
    }

    /// The only transition that permits payload: destination policy and known
    /// capacity are supplied and durably committed before Accept.
    pub async fn receive(
        &self,
        destination: FfiDestinationRequestV2,
        observer: Arc<dyn TransferObserver>,
    ) -> Result<FfiManifestV2Completion, EnvoixError> {
        on_ffi_runtime(async {
            let destination = core_destination_request(destination)?;
            let pending =
                self.pending
                    .lock()
                    .await
                    .take()
                    .ok_or_else(|| EnvoixError::Operation {
                        reason: "this authenticated offer has already been continued".into(),
                    })?;
            observer.on_started(
                u32::try_from(self.entries.len()).unwrap_or(u32::MAX),
                self.summary.total_plaintext_bytes,
            );
            let summary = match pending
                .receive(
                    destination,
                    self.state_directory.clone(),
                    &self.cancellation.token,
                )
                .await
            {
                Ok(summary) => summary,
                Err(error) => {
                    report_v2_failure(
                        observer.as_ref(),
                        &error,
                        FfiTransferDirection::Receive,
                        FfiFailurePhase::Committing,
                    );
                    return Err(op_err(error));
                }
            };
            observer.on_phase(FfiManifestV2Phase::Delivered);
            observer.on_completed(self.summary.total_plaintext_bytes);
            let saved_paths = summary
                .saved_root_paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            Ok(FfiManifestV2Completion {
                job_id: self.summary.job_id.clone(),
                entry_count: u32::try_from(summary.data_plane.entry_results.len())
                    .unwrap_or(u32::MAX),
                total_plaintext_bytes: self.summary.total_plaintext_bytes,
                delivery_proof_digest: summary.delivery_proof_digest.0.to_vec(),
                saved_paths,
            })
        })
        .await
    }

    /// Receives into Rust-owned verified staging, then awaits a typed
    /// platform save before publishing receiver results or delivery proof.
    pub async fn receive_with_platform_destination(
        &self,
        destination_request: FfiPlatformReceiveDestinationV2,
        destination: Arc<dyn ManifestV2PlatformDestination>,
        observer: Arc<dyn TransferObserver>,
    ) -> Result<FfiPlatformManifestV2Completion, EnvoixError> {
        on_ffi_runtime(async {
            let pending =
                self.pending
                    .lock()
                    .await
                    .take()
                    .ok_or_else(|| EnvoixError::Operation {
                        reason: "this authenticated offer has already been continued".into(),
                    })?;
            let prepared = prepare_platform_destination(
                &pending.offer().manifest,
                destination_request,
                destination,
            )
            .await;
            let (destination_request, result_gate) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    pending.close_with_failure().await;
                    report_v2_failure(
                        observer.as_ref(),
                        &error,
                        FfiTransferDirection::Receive,
                        FfiFailurePhase::Negotiating,
                    );
                    return Err(op_err(error));
                }
            };
            observer.on_started(
                u32::try_from(self.entries.len()).unwrap_or(u32::MAX),
                self.summary.total_plaintext_bytes,
            );
            let summary = match pending
                .receive_with_result_gate(
                    destination_request,
                    self.state_directory.clone(),
                    &result_gate,
                    &self.cancellation.token,
                )
                .await
            {
                Ok(summary) => summary,
                Err(error) => {
                    report_v2_failure(
                        observer.as_ref(),
                        &error,
                        FfiTransferDirection::Receive,
                        FfiFailurePhase::Committing,
                    );
                    return Err(op_err(error));
                }
            };
            let saved_roots = result_gate.committed_roots().map_err(op_err)?;
            observer.on_phase(FfiManifestV2Phase::Delivered);
            observer.on_completed(self.summary.total_plaintext_bytes);
            Ok(FfiPlatformManifestV2Completion {
                transfer: FfiManifestV2Completion {
                    job_id: self.summary.job_id.clone(),
                    entry_count: u32::try_from(summary.data_plane.entry_results.len())
                        .unwrap_or(u32::MAX),
                    total_plaintext_bytes: self.summary.total_plaintext_bytes,
                    delivery_proof_digest: summary.delivery_proof_digest.0.to_vec(),
                    saved_paths: Vec::new(),
                },
                saved_roots,
            })
        })
        .await
    }

    pub fn cancel(&self) {
        self.cancellation.token.cancel();
        let pending = self
            .pending
            .try_lock()
            .ok()
            .and_then(|mut pending| pending.take());
        if let Some(pending) = pending {
            match pending {
                CorePendingManifestV2Receive::Iroh(pending) => {
                    std::mem::drop(crate::ffi_runtime().spawn(pending.cancel()));
                }
                CorePendingManifestV2Receive::Native(pending) => {
                    std::mem::drop(crate::ffi_runtime().spawn(pending.cancel()));
                }
            }
        }
    }
}

struct NativeSessionEvents {
    observer: Arc<dyn TransferObserver>,
}

fn project_connection_path(
    path: &DataPath,
    event_kind: FfiConnectionPathEventKind,
) -> FfiConnectionPathEvent {
    let path_kind = match path {
        DataPath::Direct { addr } if addr.is_ipv4() => FfiDataPathKind::DirectIpv4,
        DataPath::Direct { .. } => FfiDataPathKind::DirectIpv6,
        DataPath::Relay { .. } => FfiDataPathKind::Relay,
        DataPath::WifiAware => FfiDataPathKind::WifiAware,
        DataPath::Other { .. } => FfiDataPathKind::Other,
    };
    FfiConnectionPathEvent {
        path_kind,
        event_kind,
    }
}

struct NativeAuthentication {
    vault: Arc<dyn FfiRememberedCredentialVault>,
    remember_consent: bool,
    rotation: Option<(Vec<u8>, u64)>,
    invitation_consumption: Option<InvitationConsumption>,
    authenticated: AtomicBool,
    persisted: AtomicBool,
}

struct SendAttemptContext<'a> {
    job: &'a envoix_client::api::CanonicalTransferJob,
    state_directory: PathBuf,
    config: envoix_client::api::SessionConfig,
    events: Arc<dyn EventSink>,
    cancel: &'a TransferCancelToken,
    relay: Option<&'a str>,
    vault: Arc<dyn FfiRememberedCredentialVault>,
    remember_consent: bool,
}

struct ReceiveAttemptContext<'a> {
    config: envoix_client::api::SessionConfig,
    events: Arc<dyn EventSink>,
    vault: Arc<dyn FfiRememberedCredentialVault>,
    observer: Arc<dyn TransferObserver>,
    cancel: &'a TransferCancelToken,
    relay: Option<&'a str>,
    remember_consent: bool,
}

impl NativeAuthentication {
    fn invitation(
        vault: Arc<dyn FfiRememberedCredentialVault>,
        remember_consent: bool,
        invitation_consumption: InvitationConsumption,
    ) -> Self {
        Self {
            vault,
            remember_consent,
            rotation: None,
            invitation_consumption: Some(invitation_consumption),
            authenticated: AtomicBool::new(false),
            persisted: AtomicBool::new(false),
        }
    }

    fn rotation(
        vault: Arc<dyn FfiRememberedCredentialVault>,
        opaque_credential: Vec<u8>,
        next_generation: u64,
    ) -> Self {
        Self {
            vault,
            remember_consent: false,
            rotation: Some((opaque_credential, next_generation)),
            invitation_consumption: None,
            authenticated: AtomicBool::new(false),
            persisted: AtomicBool::new(false),
        }
    }

    fn authenticated(&self) -> bool {
        self.authenticated.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn persisted(&self) -> bool {
        self.persisted.load(Ordering::Acquire)
    }
}

impl AuthenticationHandler for NativeAuthentication {
    fn remember_consent(&self) -> bool {
        self.remember_consent
    }

    fn on_authenticated(&self, outcome: AuthenticationOutcome) -> Result<(), SessionError> {
        self.authenticated.store(true, Ordering::Release);
        if let Some(consumption) = &self.invitation_consumption {
            consumption.consume();
        }
        let credential = if let Some(secret) = outcome.remember_secret {
            Some((secret.into_credential().to_opaque(), 0))
        } else {
            self.rotation.clone()
        };
        let Some((opaque, generation)) = credential else {
            return Ok(());
        };
        if !self.vault.store_remembered_credential(opaque, generation) {
            return Err(SessionError::Storage(
                "protected remembered credential could not be persisted".into(),
            ));
        }
        self.persisted.store(true, Ordering::Release);
        Ok(())
    }
}

impl EventSink for NativeSessionEvents {
    fn on_event(&self, event: TransferEvent) {
        match event {
            TransferEvent::Diagnostic { message } => self.observer.on_diagnostic(message),
            TransferEvent::Pairing { step } => {
                if let Some(phase) = pairing_phase(step) {
                    self.observer.on_phase(phase);
                }
                self.observer.on_diagnostic(format!("pairing: {step:?}"));
            }
            TransferEvent::Connecting => {
                self.observer.on_phase(FfiManifestV2Phase::Connecting);
            }
            TransferEvent::Connected { path } => {
                let event = project_connection_path(&path, FfiConnectionPathEventKind::Selected);
                self.observer.on_connection_path(event);
                self.observer
                    .on_diagnostic(format!("connected via {:?}", event.path_kind));
            }
            TransferEvent::PathChanged { path } => {
                let event = project_connection_path(&path, FfiConnectionPathEventKind::Changed);
                self.observer.on_connection_path(event);
                self.observer
                    .on_diagnostic(format!("path changed: {:?}", event.path_kind));
            }
            TransferEvent::Progress {
                bytes_transferred,
                total_bytes,
                ..
            } => self.observer.on_progress(bytes_transferred, total_bytes),
            TransferEvent::ManifestV2Phase { phase, .. } => self.observer.on_phase(match phase {
                envoix_client::api::ManifestV2ProgressPhase::Transferring => {
                    FfiManifestV2Phase::Transferring
                }
                envoix_client::api::ManifestV2ProgressPhase::Verifying => {
                    FfiManifestV2Phase::Verifying
                }
                envoix_client::api::ManifestV2ProgressPhase::Saving => FfiManifestV2Phase::Saving,
                envoix_client::api::ManifestV2ProgressPhase::WaitingForReceiverSave => {
                    FfiManifestV2Phase::WaitingForReceiverSave
                }
                envoix_client::api::ManifestV2ProgressPhase::FinalizingDelivery => {
                    FfiManifestV2Phase::FinalizingDelivery
                }
            }),
            TransferEvent::StageTiming {
                transfer_id,
                direction,
                attempt_id,
                stage,
                elapsed_us,
                delta_us,
            } => self.observer.on_stage_timing(FfiTransferStageTiming {
                stage: project_transfer_stage(stage),
                direction: project_transfer_direction(direction),
                attempt_id,
                transfer_id: transfer_id.map(|value| value.to_string()),
                elapsed_us,
                delta_us,
            }),
        }
    }
}

fn project_transfer_stage(stage: TransferStage) -> FfiTransferStage {
    match stage {
        TransferStage::SessionStarted => FfiTransferStage::SessionStarted,
        TransferStage::ConnectionReady => FfiTransferStage::ConnectionReady,
        TransferStage::AuthenticationStarted => FfiTransferStage::AuthenticationStarted,
        TransferStage::AuthenticationComplete => FfiTransferStage::AuthenticationComplete,
        TransferStage::ManifestOffer => FfiTransferStage::ManifestOffer,
        TransferStage::ManifestAccepted => FfiTransferStage::ManifestAccepted,
        TransferStage::FirstPayload => FfiTransferStage::FirstPayload,
        TransferStage::PayloadComplete => FfiTransferStage::PayloadComplete,
        TransferStage::DeliveryComplete => FfiTransferStage::DeliveryComplete,
        TransferStage::Canceled => FfiTransferStage::Canceled,
        TransferStage::Failed => FfiTransferStage::Failed,
    }
}

fn project_transfer_direction(direction: CoreTransferDirection) -> FfiTransferDirection {
    match direction {
        CoreTransferDirection::Send => FfiTransferDirection::Send,
        CoreTransferDirection::Receive => FfiTransferDirection::Receive,
    }
}

fn pairing_phase(step: PairingStep) -> Option<FfiManifestV2Phase> {
    match step {
        PairingStep::Joining => Some(FfiManifestV2Phase::WaitingForPeer),
        PairingStep::Matched | PairingStep::Exchanged => Some(FfiManifestV2Phase::Pairing),
    }
}

#[uniffi::export]
pub async fn send_transfer_job_v2(
    job: Arc<FfiTransferJobV2>,
    settings: EnvoixRuntimeSettings,
    request: FfiTransferRequest,
    state_directory: String,
    cancellation: Arc<FfiManifestV2Cancellation>,
    credential_vault: Arc<dyn FfiRememberedCredentialVault>,
    observer: Arc<dyn TransferObserver>,
) -> Result<FfiManifestV2Completion, EnvoixError> {
    spawn_on_ffi_runtime(async move {
        if request.direction != FfiTransferDirection::Send {
            return Err(EnvoixError::Operation {
                reason: "send_transfer_job_v2 requires a send request".into(),
            });
        }
        let state_directory = required_directory(state_directory, "state_directory")?;
        let job = job.clone_sealed_job().await?;
        let manifest = job
            .manifest()
            .expect("clone_sealed_job guarantees a manifest")
            .clone();
        observer.on_started(
            u32::try_from(manifest.entries.len()).unwrap_or(u32::MAX),
            manifest.totals.total_plaintext_bytes,
        );
        let attempts = peer_sources_for_request(&settings, &request)?;
        let mut last_error = None;
        for attempt in attempts {
            let options =
                transfer_options_for_request(&settings, &request, attempt.path_policy_override)?;
            let client = build_client_for_request(&settings, &request)?;
            let config = client.session_config(&options);
            let events: Arc<dyn EventSink> = Arc::new(NativeSessionEvents {
                observer: observer.clone(),
            });
            let result = send_attempt(
                &attempt.source,
                SendAttemptContext {
                    job: &job,
                    state_directory: state_directory.clone(),
                    config,
                    events,
                    cancel: &cancellation.token,
                    relay: options.relay.as_deref(),
                    vault: credential_vault.clone(),
                    remember_consent: request.remember_consent,
                },
            )
            .await;
            match result {
                Ok(summary) => {
                    observer.on_phase(FfiManifestV2Phase::Delivered);
                    observer.on_completed(manifest.totals.total_plaintext_bytes);
                    return Ok(FfiManifestV2Completion {
                        job_id: encode_job_id(manifest.job_id),
                        entry_count: u32::try_from(summary.data_plane.entry_results.len())
                            .unwrap_or(u32::MAX),
                        total_plaintext_bytes: manifest.totals.total_plaintext_bytes,
                        delivery_proof_digest: summary.delivery_proof_digest.0.to_vec(),
                        saved_paths: Vec::new(),
                    });
                }
                Err(error)
                    if !cancellation.token.is_cancelled() && can_try_next_send_route(&error) =>
                {
                    observer.on_diagnostic(format!("route failed; trying next route: {error}"));
                    last_error = Some(error);
                }
                Err(error) => {
                    report_v2_failure(
                        observer.as_ref(),
                        &error,
                        FfiTransferDirection::Send,
                        FfiFailurePhase::Transferring,
                    );
                    return Err(op_err(error));
                }
            }
        }
        let error = last_error.unwrap_or_else(|| {
            SessionError::InvalidInput("no canonical send route is available".into())
        });
        report_v2_failure(
            observer.as_ref(),
            &error,
            FfiTransferDirection::Send,
            FfiFailurePhase::Connecting,
        );
        Err(op_err(error))
    })
    .await
}

/// Runs a Nearby Room transfer on one iroh endpoint carrying Wi-Fi Aware,
/// direct IP, and relay candidates. The authenticated Room peer must be the
/// same endpoint discovered during Wi-Fi Aware bootstrap.
#[allow(clippy::too_many_arguments)]
#[uniffi::export]
pub async fn send_transfer_job_v2_nearby_hybrid(
    job: Arc<FfiTransferJobV2>,
    settings: EnvoixRuntimeSettings,
    request: FfiTransferRequest,
    state_directory: String,
    transport: Arc<dyn FfiNativeDatagramTransport>,
    maximum_datagram_size: u32,
    cancellation: Arc<FfiManifestV2Cancellation>,
    credential_vault: Arc<dyn FfiRememberedCredentialVault>,
    observer: Arc<dyn TransferObserver>,
) -> Result<FfiManifestV2Completion, EnvoixError> {
    spawn_on_ffi_runtime(async move {
        if request.direction != FfiTransferDirection::Send {
            return Err(EnvoixError::Operation {
                reason: "send_transfer_job_v2_nearby_hybrid requires a send request".into(),
            });
        }
        let state_directory = required_directory(state_directory, "state_directory")?;
        let (broker, lease, config) = nearby_hybrid_room_context(&settings, &request)?;
        let job = job.clone_sealed_job().await?;
        let manifest = job
            .manifest()
            .expect("clone_sealed_job guarantees a manifest")
            .clone();
        observer.on_started(
            u32::try_from(manifest.entries.len()).unwrap_or(u32::MAX),
            manifest.totals.total_plaintext_bytes,
        );
        let events: Arc<dyn EventSink> = Arc::new(NativeSessionEvents {
            observer: observer.clone(),
        });
        let authentication = NativeAuthentication::invitation(
            credential_vault,
            request.remember_consent,
            lease.consumption(),
        );
        let result = send_manifest_v2_via_room_hybrid_with_authentication(
            core_datagram_transport(transport, request.path_policy),
            maximum_datagram_size,
            broker,
            lease.bootstrap().clone(),
            &job,
            state_directory,
            config,
            events,
            &cancellation.token,
            &authentication,
        )
        .await;
        if result.is_ok() || authentication.authenticated() {
            lease.consume();
        }
        let summary = result.map_err(|error| {
            report_v2_failure(
                observer.as_ref(),
                &error,
                FfiTransferDirection::Send,
                FfiFailurePhase::Transferring,
            );
            op_err(error)
        })?;
        observer.on_phase(FfiManifestV2Phase::Delivered);
        observer.on_completed(manifest.totals.total_plaintext_bytes);
        Ok(FfiManifestV2Completion {
            job_id: encode_job_id(manifest.job_id),
            entry_count: u32::try_from(summary.data_plane.entry_results.len()).unwrap_or(u32::MAX),
            total_plaintext_bytes: manifest.totals.total_plaintext_bytes,
            delivery_proof_digest: summary.delivery_proof_digest.0.to_vec(),
            saved_paths: Vec::new(),
        })
    })
    .await
}

/// Runs the canonical sender over a platform-established Wi-Fi Aware stream.
/// The invitation token still authenticates both peers inside Rust.
#[uniffi::export]
pub async fn send_transfer_job_v2_over_native_transport(
    job: Arc<FfiTransferJobV2>,
    pairing_token: String,
    state_directory: String,
    transport: Arc<dyn FfiNativeDuplexTransport>,
    cancellation: Arc<FfiManifestV2Cancellation>,
    observer: Arc<dyn TransferObserver>,
) -> Result<FfiNativeManifestV2Completion, EnvoixError> {
    send_transfer_job_v2_over_platform_transport(
        job,
        pairing_token,
        state_directory,
        FfiPlatformManifestTransport::Stream(transport),
        cancellation,
        observer,
    )
    .await
}

/// Runs the canonical sender over iroh QUIC carried by a
/// platform-established Wi-Fi Aware datagram channel.
#[uniffi::export]
pub async fn send_transfer_job_v2_over_datagram_transport(
    job: Arc<FfiTransferJobV2>,
    pairing_token: String,
    state_directory: String,
    transport: Arc<dyn FfiNativeDatagramTransport>,
    maximum_datagram_size: u32,
    cancellation: Arc<FfiManifestV2Cancellation>,
    observer: Arc<dyn TransferObserver>,
) -> Result<FfiNativeManifestV2Completion, EnvoixError> {
    send_transfer_job_v2_over_platform_transport(
        job,
        pairing_token,
        state_directory,
        FfiPlatformManifestTransport::Datagram {
            transport,
            maximum_datagram_size,
        },
        cancellation,
        observer,
    )
    .await
}

async fn send_transfer_job_v2_over_platform_transport(
    job: Arc<FfiTransferJobV2>,
    pairing_token: String,
    state_directory: String,
    transport: FfiPlatformManifestTransport,
    cancellation: Arc<FfiManifestV2Cancellation>,
    observer: Arc<dyn TransferObserver>,
) -> Result<FfiNativeManifestV2Completion, EnvoixError> {
    spawn_on_ffi_runtime(async move {
        let state_directory = required_directory(state_directory, "state_directory")?;
        let pairing = PairingConfig::spake2_shared_token(pairing_token).map_err(op_err)?;
        let job = job.clone_sealed_job().await?;
        let manifest = job
            .manifest()
            .expect("clone_sealed_job guarantees a manifest")
            .clone();
        observer.on_started(
            u32::try_from(manifest.entries.len()).unwrap_or(u32::MAX),
            manifest.totals.total_plaintext_bytes,
        );
        let events: Arc<dyn EventSink> = Arc::new(NativeSessionEvents {
            observer: observer.clone(),
        });
        let result = match transport {
            FfiPlatformManifestTransport::Datagram {
                transport,
                maximum_datagram_size,
            } => {
                send_manifest_v2_over_datagram_transport(
                    core_datagram_transport(transport, FfiPathPolicy::WifiAwareOnly),
                    maximum_datagram_size,
                    &job,
                    state_directory,
                    &pairing,
                    events,
                    &cancellation.token,
                )
                .await
            }
            FfiPlatformManifestTransport::Stream(transport) => {
                send_manifest_v2_over_native_transport(
                    core_native_transport(transport),
                    &job,
                    state_directory,
                    &pairing,
                    events,
                    &cancellation.token,
                )
                .await
            }
        };
        let summary = match result {
            Ok(summary) => summary,
            Err(error) => {
                report_v2_failure(
                    observer.as_ref(),
                    &error,
                    FfiTransferDirection::Send,
                    FfiFailurePhase::Transferring,
                );
                return Err(op_err(error));
            }
        };
        observer.on_phase(FfiManifestV2Phase::Delivered);
        observer.on_completed(manifest.totals.total_plaintext_bytes);
        Ok(FfiNativeManifestV2Completion {
            transfer: FfiManifestV2Completion {
                job_id: encode_job_id(manifest.job_id),
                entry_count: u32::try_from(summary.data_plane.entry_results.len())
                    .unwrap_or(u32::MAX),
                total_plaintext_bytes: manifest.totals.total_plaintext_bytes,
                delivery_proof_digest: summary.delivery_proof_digest.0.to_vec(),
                saved_paths: Vec::new(),
            },
            selected_path: FfiSelectedDataPath::WifiAware,
        })
    })
    .await
}

#[uniffi::export]
pub async fn receive_transfer_offer_v2(
    settings: EnvoixRuntimeSettings,
    request: FfiTransferRequest,
    state_directory: String,
    cancellation: Arc<FfiManifestV2Cancellation>,
    credential_vault: Arc<dyn FfiRememberedCredentialVault>,
    observer: Arc<dyn TransferObserver>,
) -> Result<Arc<FfiPendingManifestV2Receive>, EnvoixError> {
    spawn_on_ffi_runtime(async move {
        if request.direction != FfiTransferDirection::Receive {
            return Err(EnvoixError::Operation {
                reason: "receive_transfer_offer_v2 requires a receive request".into(),
            });
        }
        let state_directory = required_directory(state_directory, "state_directory")?;
        let attempts = peer_sources_for_request(&settings, &request)?;
        receive_offer_from_attempts(
            settings,
            request,
            attempts,
            state_directory,
            cancellation,
            credential_vault,
            observer,
        )
        .await
    })
    .await
}

/// Receives a Nearby Room offer on one iroh endpoint carrying Wi-Fi Aware,
/// direct IP, and relay candidates.
#[allow(clippy::too_many_arguments)]
#[uniffi::export]
pub async fn receive_transfer_offer_v2_nearby_hybrid(
    settings: EnvoixRuntimeSettings,
    request: FfiTransferRequest,
    state_directory: String,
    transport: Arc<dyn FfiNativeDatagramTransport>,
    maximum_datagram_size: u32,
    cancellation: Arc<FfiManifestV2Cancellation>,
    credential_vault: Arc<dyn FfiRememberedCredentialVault>,
    observer: Arc<dyn TransferObserver>,
) -> Result<Arc<FfiPendingManifestV2Receive>, EnvoixError> {
    spawn_on_ffi_runtime(async move {
        if request.direction != FfiTransferDirection::Receive {
            return Err(EnvoixError::Operation {
                reason: "receive_transfer_offer_v2_nearby_hybrid requires a receive request".into(),
            });
        }
        let state_directory = required_directory(state_directory, "state_directory")?;
        let (broker, lease, config) = nearby_hybrid_room_context(&settings, &request)?;
        let events: Arc<dyn EventSink> = Arc::new(NativeSessionEvents {
            observer: observer.clone(),
        });
        let authentication = NativeAuthentication::invitation(
            credential_vault,
            request.remember_consent,
            lease.consumption(),
        );
        let result = receive_manifest_v2_offer_via_room_hybrid_with_authentication(
            core_datagram_transport(transport, request.path_policy),
            maximum_datagram_size,
            broker,
            lease.bootstrap().clone(),
            listen_addrs(&config),
            config,
            events,
            &cancellation.token,
            &authentication,
        )
        .await;
        if result.is_ok() || authentication.authenticated() {
            lease.consume();
        }
        let pending = result.map_err(|error| {
            report_v2_failure(
                observer.as_ref(),
                &error,
                FfiTransferDirection::Receive,
                FfiFailurePhase::Connecting,
            );
            op_err(error)
        })?;
        let selected_path = match pending.selected_data_path() {
            Some(DataPath::WifiAware) => FfiSelectedDataPath::WifiAware,
            _ => FfiSelectedDataPath::Unknown,
        };
        Ok(Arc::new(project_pending_offer(
            CorePendingManifestV2Receive::Iroh(Box::new(pending)),
            state_directory,
            cancellation,
            selected_path,
        )))
    })
    .await
}

/// Authenticates and projects a canonical receiver offer over a
/// platform-established Wi-Fi Aware stream. No payload is accepted until the
/// returned pending offer receives a destination decision.
#[uniffi::export]
pub async fn receive_transfer_offer_v2_over_native_transport(
    pairing_token: String,
    state_directory: String,
    transport: Arc<dyn FfiNativeDuplexTransport>,
    cancellation: Arc<FfiManifestV2Cancellation>,
    observer: Arc<dyn TransferObserver>,
) -> Result<Arc<FfiPendingManifestV2Receive>, EnvoixError> {
    receive_transfer_offer_v2_over_platform_transport(
        pairing_token,
        state_directory,
        FfiPlatformManifestTransport::Stream(transport),
        cancellation,
        observer,
    )
    .await
}

/// Authenticates and projects a canonical receiver offer over iroh QUIC
/// carried by a platform-established Wi-Fi Aware datagram channel.
#[uniffi::export]
pub async fn receive_transfer_offer_v2_over_datagram_transport(
    pairing_token: String,
    state_directory: String,
    transport: Arc<dyn FfiNativeDatagramTransport>,
    maximum_datagram_size: u32,
    cancellation: Arc<FfiManifestV2Cancellation>,
    observer: Arc<dyn TransferObserver>,
) -> Result<Arc<FfiPendingManifestV2Receive>, EnvoixError> {
    receive_transfer_offer_v2_over_platform_transport(
        pairing_token,
        state_directory,
        FfiPlatformManifestTransport::Datagram {
            transport,
            maximum_datagram_size,
        },
        cancellation,
        observer,
    )
    .await
}

async fn receive_transfer_offer_v2_over_platform_transport(
    pairing_token: String,
    state_directory: String,
    transport: FfiPlatformManifestTransport,
    cancellation: Arc<FfiManifestV2Cancellation>,
    observer: Arc<dyn TransferObserver>,
) -> Result<Arc<FfiPendingManifestV2Receive>, EnvoixError> {
    spawn_on_ffi_runtime(async move {
        let state_directory = required_directory(state_directory, "state_directory")?;
        let pairing = PairingConfig::spake2_shared_token(pairing_token).map_err(op_err)?;
        let events: Arc<dyn EventSink> = Arc::new(NativeSessionEvents {
            observer: observer.clone(),
        });
        let pending = match transport {
            FfiPlatformManifestTransport::Datagram {
                transport,
                maximum_datagram_size,
            } => receive_manifest_v2_offer_over_datagram_transport(
                core_datagram_transport(transport, FfiPathPolicy::WifiAwareOnly),
                maximum_datagram_size,
                &pairing,
                events,
                &cancellation.token,
            )
            .await
            .map(|pending| CorePendingManifestV2Receive::Iroh(Box::new(pending))),
            FfiPlatformManifestTransport::Stream(transport) => {
                receive_manifest_v2_offer_over_native_transport(
                    core_native_transport(transport),
                    &pairing,
                    events,
                    &cancellation.token,
                )
                .await
                .map(|pending| CorePendingManifestV2Receive::Native(Box::new(pending)))
            }
        }
        .map_err(|error| {
            report_v2_failure(
                observer.as_ref(),
                &error,
                FfiTransferDirection::Receive,
                FfiFailurePhase::Connecting,
            );
            op_err(error)
        })?;
        Ok(Arc::new(project_pending_offer(
            pending,
            state_directory,
            cancellation,
            FfiSelectedDataPath::WifiAware,
        )))
    })
    .await
}

async fn receive_offer_from_attempts(
    settings: EnvoixRuntimeSettings,
    request: FfiTransferRequest,
    attempts: Vec<super::RouteAttempt>,
    state_directory: PathBuf,
    cancellation: Arc<FfiManifestV2Cancellation>,
    credential_vault: Arc<dyn FfiRememberedCredentialVault>,
    observer: Arc<dyn TransferObserver>,
) -> Result<Arc<FfiPendingManifestV2Receive>, EnvoixError> {
    if attempts.len() == 1 {
        let attempt = attempts
            .into_iter()
            .next()
            .ok_or_else(|| EnvoixError::Operation {
                reason: "no canonical receive route is available".into(),
            })?;
        let pending = receive_one_offer_attempt(
            &settings,
            &request,
            attempt,
            credential_vault,
            observer.clone(),
            &cancellation.token,
        )
        .await
        .map_err(|error| {
            report_v2_failure(
                observer.as_ref(),
                &error,
                FfiTransferDirection::Receive,
                FfiFailurePhase::Connecting,
            );
            op_err(error)
        })?;
        return Ok(Arc::new(project_pending_offer(
            CorePendingManifestV2Receive::Iroh(Box::new(pending)),
            state_directory,
            cancellation,
            FfiSelectedDataPath::Unknown,
        )));
    }

    let mut routes = JoinSet::new();
    let mut route_cancellations = Vec::with_capacity(attempts.len());
    for (index, attempt) in attempts.into_iter().enumerate() {
        let route_cancellation = TransferCancelToken::new();
        route_cancellations.push(route_cancellation.clone());
        let settings = settings.clone();
        let request = request.clone();
        let credential_vault = credential_vault.clone();
        let observer = observer.clone();
        routes.spawn(async move {
            let result = receive_one_offer_attempt(
                &settings,
                &request,
                attempt,
                credential_vault,
                observer,
                &route_cancellation,
            )
            .await;
            (index, result)
        });
    }

    let mut last_error = None;
    loop {
        tokio::select! {
            joined = routes.join_next() => match joined {
                Some(Ok((winner, Ok(pending)))) => {
                    for (index, token) in route_cancellations.iter().enumerate() {
                        if index != winner {
                            token.cancel();
                        }
                    }
                    while routes.join_next().await.is_some() {}
                    return Ok(Arc::new(project_pending_offer(
                        CorePendingManifestV2Receive::Iroh(Box::new(pending)),
                        state_directory,
                        cancellation,
                        FfiSelectedDataPath::Unknown,
                    )));
                }
                Some(Ok((_, Err(error @ SessionError::InvitationConsumed(_))))) => {
                    route_cancellations.iter().for_each(TransferCancelToken::cancel);
                    while routes.join_next().await.is_some() {}
                    report_v2_failure(
                        observer.as_ref(),
                        &error,
                        FfiTransferDirection::Receive,
                        FfiFailurePhase::Authenticating,
                    );
                    return Err(op_err(error));
                }
                Some(Ok((_, Err(error)))) => {
                    observer.on_diagnostic(format!("receive route failed; keeping other routes active: {error}"));
                    last_error = Some(error);
                    if routes.is_empty() {
                        break;
                    }
                }
                Some(Err(error)) => {
                    last_error = Some(SessionError::Transfer(format!("receive route task failed: {error}")));
                    if routes.is_empty() {
                        break;
                    }
                }
                None => break,
            },
            () = cancellation.token.cancelled() => {
                route_cancellations.iter().for_each(TransferCancelToken::cancel);
                while routes.join_next().await.is_some() {}
                let error = SessionError::Cancelled;
                report_v2_failure(
                    observer.as_ref(),
                    &error,
                    FfiTransferDirection::Receive,
                    FfiFailurePhase::Connecting,
                );
                return Err(op_err(error));
            }
        }
    }
    let error = last_error.unwrap_or_else(|| {
        SessionError::InvalidInput("no canonical receive route is available".into())
    });
    report_v2_failure(
        observer.as_ref(),
        &error,
        FfiTransferDirection::Receive,
        FfiFailurePhase::Connecting,
    );
    Err(op_err(error))
}

async fn receive_one_offer_attempt(
    settings: &EnvoixRuntimeSettings,
    request: &FfiTransferRequest,
    attempt: super::RouteAttempt,
    credential_vault: Arc<dyn FfiRememberedCredentialVault>,
    observer: Arc<dyn TransferObserver>,
    cancel: &TransferCancelToken,
) -> Result<PendingManifestV2Receive, SessionError> {
    let options = transfer_options_for_request(settings, request, attempt.path_policy_override)
        .map_err(|error| SessionError::InvalidInput(error.to_string()))?;
    let client = build_client_for_request(settings, request)
        .map_err(|error| SessionError::InvalidInput(error.to_string()))?;
    let config = client.session_config(&options);
    let events: Arc<dyn EventSink> = Arc::new(NativeSessionEvents {
        observer: observer.clone(),
    });
    receive_offer_attempt(
        &attempt.source,
        ReceiveAttemptContext {
            config,
            events,
            vault: credential_vault,
            observer,
            cancel,
            relay: options.relay.as_deref(),
            remember_consent: request.remember_consent,
        },
    )
    .await
}

fn nearby_hybrid_room_context(
    settings: &EnvoixRuntimeSettings,
    request: &FfiTransferRequest,
) -> Result<
    (
        envoix_client::api::EndpointAddr,
        InvitationLease,
        envoix_client::api::SessionConfig,
    ),
    EnvoixError,
> {
    if !matches!(
        request.mode,
        FfiTransferMode::Room | FfiTransferMode::Invite
    ) {
        return Err(EnvoixError::Operation {
            reason: "Nearby hybrid transport requires a one-time invitation".into(),
        });
    }
    if request.path_policy == FfiPathPolicy::RelayOnly {
        return Err(EnvoixError::Operation {
            reason: "Nearby hybrid transport is incompatible with relay-only routing".into(),
        });
    }
    if !request.rendezvous.use_room || !request.rendezvous.internet_available {
        return Err(EnvoixError::Operation {
            reason: "Nearby hybrid transport requires an available Room rendezvous route".into(),
        });
    }
    let (secret_ref, broker) = peer_sources_for_request(settings, request)?
        .into_iter()
        .find_map(|attempt| match attempt.source {
            PeerSource::Invitation {
                secret_ref, broker, ..
            } => Some((secret_ref, broker)),
            _ => None,
        })
        .ok_or_else(|| EnvoixError::Operation {
            reason: "Nearby hybrid transport has no invitation rendezvous route".into(),
        })?;
    let lease = acquire_invitation(&secret_ref).map_err(op_err)?;
    // Only the broker uses normal routing in strict mode. The datagram
    // transport separately constrains the file endpoint before it binds.
    let options = if request.path_policy == FfiPathPolicy::WifiAwareOnly {
        crate::transfer_options_for_path(settings, request, envoix_client::api::PathPolicy::Auto)?
    } else {
        transfer_options_for_request(settings, request, None)?
    };
    let client = build_client_for_request(settings, request)?;
    let config = client.session_config(&options);
    let broker = parse_broker_addr(&broker, options.relay.as_deref()).map_err(op_err)?;
    Ok((broker, lease, config))
}

fn can_try_next_send_route(error: &SessionError) -> bool {
    // Changing the transport cannot resolve a rejection by the destination.
    !matches!(
        error,
        SessionError::InvitationConsumed(_) | SessionError::PeerCause(_)
    )
}

async fn send_attempt(
    source: &PeerSource,
    context: SendAttemptContext<'_>,
) -> Result<envoix_client::api::SenderManifestV2SessionSummary, SessionError> {
    let SendAttemptContext {
        job,
        state_directory,
        config,
        events,
        cancel,
        relay,
        vault,
        remember_consent,
    } = context;
    match source {
        PeerSource::Manual { peer, token_ref } => {
            let token = acquire_shared_token(token_ref).map_err(op_err_core)?;
            let pairing = PairingConfig::spake2_shared_token(token)?;
            send_manifest_v2_manual(
                peer.clone(),
                job,
                state_directory,
                config,
                &pairing,
                events,
                cancel,
            )
            .await
        }
        PeerSource::Invitation {
            secret_ref, broker, ..
        } => {
            let lease = acquire_invitation(secret_ref).map_err(op_err_core)?;
            let broker = parse_broker_addr(broker, relay)?;
            let authentication =
                NativeAuthentication::invitation(vault, remember_consent, lease.consumption());
            let result = send_manifest_v2_via_room_with_authentication(
                broker,
                lease.bootstrap().clone(),
                job,
                state_directory,
                config,
                events,
                cancel,
                &authentication,
            )
            .await;
            if result.is_ok() || authentication.authenticated() {
                lease.consume();
            }
            result
        }
        PeerSource::Remembered {
            credential_ref,
            generation,
            previous_generation,
            broker,
        } => {
            let credential = acquire_remembered_credential(credential_ref).map_err(op_err_core)?;
            let broker_addr = parse_broker_addr(broker, relay)?;
            let generations = remembered_generation_attempts(
                *generation,
                *previous_generation,
                RememberedGenerationRole::Connector,
            )
            .map_err(|error| SessionError::InvalidInput(error.to_string()))?;
            let mut last_error = None;
            for generation in generations {
                let next_generation = generation.checked_add(1).ok_or_else(|| {
                    SessionError::InvalidInput(
                        "remembered credential generation is exhausted".into(),
                    )
                })?;
                let authentication = NativeAuthentication::rotation(
                    vault.clone(),
                    credential.to_opaque(),
                    next_generation,
                );
                let result = send_manifest_v2_via_remembered(
                    broker_addr.clone(),
                    broker.clone(),
                    credential.derive_session(generation),
                    job,
                    state_directory.clone(),
                    config.clone(),
                    events.clone(),
                    cancel,
                    &authentication,
                )
                .await;
                if (RememberedAttemptOutcome {
                    succeeded: result.is_ok(),
                    authenticated: authentication.authenticated(),
                    canceled: cancel.is_cancelled(),
                })
                .should_stop_fallback()
                {
                    return result;
                }
                last_error = result.err();
            }
            Err(last_error.unwrap_or_else(|| {
                SessionError::InvalidInput("remembered credential has no usable generation".into())
            }))
        }
        PeerSource::Mdns {
            token_ref: Some(token_ref),
        } => {
            let token = acquire_shared_token(token_ref).map_err(op_err_core)?;
            let pairing = PairingConfig::spake2_shared_token(token)?;
            send_manifest_v2_enable_mdns(
                job.clone(),
                state_directory,
                config,
                &pairing,
                events,
                cancel.clone(),
            )
            .await
        }
        _ => Err(SessionError::InvalidInput(
            "selected route cannot dial a canonical receiver".into(),
        )),
    }
}

async fn receive_offer_attempt(
    source: &PeerSource,
    context: ReceiveAttemptContext<'_>,
) -> Result<PendingManifestV2Receive, SessionError> {
    let ReceiveAttemptContext {
        config,
        events,
        vault,
        observer,
        cancel,
        relay,
        remember_consent,
    } = context;
    let listen = config.clone();
    match source {
        PeerSource::ShowManual { token_ref } => {
            let token_ref = token_ref.as_ref().ok_or_else(|| {
                SessionError::InvalidInput(
                    "manual receiver display requires a caller-owned pairing token".into(),
                )
            })?;
            let token = acquire_shared_token(token_ref).map_err(op_err_core)?;
            let pairing = PairingConfig::spake2_shared_token(token)?;
            receive_manifest_v2_offer_with_bound_peer(
                listen_addrs(&listen),
                config,
                &pairing,
                events,
                move |peer, _| {
                    observer.on_invite_ready(peer.to_string());
                },
                cancel,
            )
            .await
        }
        PeerSource::Mdns { token_ref } => {
            let token = token_ref
                .as_ref()
                .map(|token_ref| acquire_shared_token(token_ref).map_err(op_err_core))
                .unwrap_or_else(generate_token)?;
            let pairing = PairingConfig::spake2_shared_token(token.clone())?;
            receive_manifest_v2_offer_enable_mdns(
                listen_addrs(&listen),
                config,
                &pairing,
                events,
                move |peer, _relay_urls| {
                    observer.on_invite_ready(peer.to_string());
                },
                cancel,
            )
            .await
        }
        PeerSource::Invitation {
            secret_ref, broker, ..
        } => {
            let lease = acquire_invitation(secret_ref).map_err(op_err_core)?;
            let broker = parse_broker_addr(broker, relay)?;
            let authentication =
                NativeAuthentication::invitation(vault, remember_consent, lease.consumption());
            let result = receive_manifest_v2_offer_via_room_with_authentication(
                broker,
                lease.bootstrap().clone(),
                listen_addrs(&listen),
                config,
                events,
                cancel,
                &authentication,
            )
            .await;
            if result.is_ok() || authentication.authenticated() {
                lease.consume();
            }
            result
        }
        PeerSource::Remembered {
            credential_ref,
            generation,
            previous_generation,
            broker,
        } => {
            let credential = acquire_remembered_credential(credential_ref).map_err(op_err_core)?;
            let broker_addr = parse_broker_addr(broker, relay)?;
            let generations = remembered_generation_attempts(
                *generation,
                *previous_generation,
                RememberedGenerationRole::Responder,
            )
            .map_err(|error| SessionError::InvalidInput(error.to_string()))?;
            let last_index = generations.len() - 1;
            let mut last_error = None;
            for (index, generation) in generations.into_iter().enumerate() {
                let next_generation = generation.checked_add(1).ok_or_else(|| {
                    SessionError::InvalidInput(
                        "remembered credential generation is exhausted".into(),
                    )
                })?;
                let authentication = NativeAuthentication::rotation(
                    vault.clone(),
                    credential.to_opaque(),
                    next_generation,
                );
                let receive = receive_manifest_v2_offer_via_remembered(
                    broker_addr.clone(),
                    broker.clone(),
                    credential.derive_session(generation),
                    listen_addrs(&listen),
                    config.clone(),
                    events.clone(),
                    cancel,
                    &authentication,
                );
                let result = if index < last_index {
                    match tokio::time::timeout(std::time::Duration::from_secs(35), receive).await {
                        Ok(result) => result,
                        Err(_) => Err(SessionError::Transport(
                            "current remembered generation did not find the peer".into(),
                        )),
                    }
                } else {
                    receive.await
                };
                if (RememberedAttemptOutcome {
                    succeeded: result.is_ok(),
                    authenticated: authentication.authenticated(),
                    canceled: cancel.is_cancelled(),
                })
                .should_stop_fallback()
                {
                    return result;
                }
                last_error = result.err();
            }
            Err(last_error.unwrap_or_else(|| {
                SessionError::InvalidInput("remembered credential has no usable generation".into())
            }))
        }
        _ => Err(SessionError::InvalidInput(
            "selected route cannot listen for a canonical sender".into(),
        )),
    }
}

fn project_pending_offer(
    pending: CorePendingManifestV2Receive,
    state_directory: PathBuf,
    cancellation: Arc<FfiManifestV2Cancellation>,
    selected_path: FfiSelectedDataPath,
) -> FfiPendingManifestV2Receive {
    let manifest = &pending.offer().manifest;
    let total = manifest.totals.total_plaintext_bytes;
    let summary = FfiManifestOfferSummaryV2 {
        job_id: encode_job_id(manifest.job_id),
        generation: manifest.generation,
        selection_revision: manifest.selection_revision,
        root_count: u32::try_from(manifest.roots.len()).unwrap_or(u32::MAX),
        file_count: manifest.totals.file_count,
        directory_count: manifest.totals.directory_count,
        total_plaintext_bytes: total,
        exceptional_offer: total > envoix_client::api::AUTO_RECEIVE_PLAINTEXT_LIMIT_BYTES,
    };
    let entries = manifest
        .entries
        .iter()
        .map(|entry| FfiManifestOfferEntryV2 {
            entry_id: entry.entry_id,
            root_id: entry.root_id,
            parent_entry_id: entry.parent_entry_id,
            name: entry.component.clone(),
            kind: match entry.kind {
                envoix_client::api::ManifestEntryKindV2::RegularFile => {
                    FfiManifestEntryKindV2::File
                }
                envoix_client::api::ManifestEntryKindV2::Directory => {
                    FfiManifestEntryKindV2::Directory
                }
            },
            plaintext_size: entry.plaintext_size,
            digest_known: matches!(
                entry.content_digest,
                envoix_client::api::EntryContentDigestV2::Known(_)
            ),
        })
        .collect();
    FfiPendingManifestV2Receive {
        pending: Mutex::new(Some(pending)),
        summary,
        entries,
        state_directory,
        cancellation,
        selected_path,
    }
}

fn core_destination_request(
    request: FfiDestinationRequestV2,
) -> Result<DestinationRequestV2, EnvoixError> {
    Ok(DestinationRequestV2 {
        target_directory: required_directory(request.target_directory, "target_directory")?,
        copy_staging_directory: request
            .copy_staging_directory
            .filter(|path| !path.trim().is_empty())
            .map(PathBuf::from),
        decision: match request.decision {
            FfiDestinationDecisionV2::SaveDirectly => DestinationDecisionV2::UseDirectSave,
            FfiDestinationDecisionV2::CopyAfterVerify => {
                DestinationDecisionV2::ContinueWithCopyAfterVerify
            }
        },
        target_allocatable_bytes: request.target_allocatable_bytes,
        staging_allocatable_bytes: request.staging_allocatable_bytes,
        stable_object_identity: request.stable_object_identity,
        exceptional_transfer_approved: request.exceptional_transfer_approved,
        preplanned_root_names: None,
    })
}

fn listen_addrs(config: &envoix_client::api::SessionConfig) -> envoix_client::BindAddrs {
    // SessionConfig does not own listen addresses; native options currently
    // freeze the canonical dual-stack ephemeral binding.
    let _ = config;
    envoix_client::BindAddrs::dual_stack(0)
}

fn required_directory(value: String, field: &str) -> Result<PathBuf, EnvoixError> {
    if value.trim().is_empty() {
        return Err(EnvoixError::Operation {
            reason: format!("{field} must not be empty"),
        });
    }
    Ok(PathBuf::from(value))
}

fn encode_job_id(job_id: envoix_client::api::JobIdV2) -> String {
    job_id.0.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn generate_token() -> Result<String, SessionError> {
    let mut bytes = [0_u8; 18];
    getrandom::fill(&mut bytes)
        .map_err(|error| SessionError::Crypto(format!("token entropy unavailable: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn report_v2_failure(
    observer: &dyn TransferObserver,
    error: &SessionError,
    direction: FfiTransferDirection,
    fallback_phase: FfiFailurePhase,
) {
    let projection = project_session_failure(
        error,
        app_transfer_direction(direction),
        app_failure_phase(fallback_phase),
    );
    let failure = projection.failure;
    observer.on_transfer_failed(FfiTransferFailure {
        code: ffi_failure_code(failure.code),
        category: ffi_failure_category(failure.code.category()),
        phase: ffi_failure_phase(failure.phase),
        origin: ffi_failure_origin(projection.origin),
        direction,
        retryable: failure.retryable,
        recovery_action: ffi_recovery_action(failure.recovery_action),
        outcome: ffi_failure_outcome(failure.outcome()),
        session_disposition: ffi_failure_session_disposition(failure.session_disposition()),
        user_message_key: failure.code.user_message_key().into(),
        diagnostic_message: error.to_string(),
    });
}

fn app_transfer_direction(direction: FfiTransferDirection) -> AppTransferDirection {
    match direction {
        FfiTransferDirection::Send => AppTransferDirection::Send,
        FfiTransferDirection::Receive => AppTransferDirection::Receive,
    }
}

fn app_failure_phase(phase: FfiFailurePhase) -> AppFailurePhase {
    match phase {
        FfiFailurePhase::Setup => AppFailurePhase::Setup,
        FfiFailurePhase::Pairing => AppFailurePhase::Pairing,
        FfiFailurePhase::Connecting => AppFailurePhase::Connecting,
        FfiFailurePhase::Authenticating => AppFailurePhase::Authenticating,
        FfiFailurePhase::Negotiating => AppFailurePhase::Negotiating,
        FfiFailurePhase::Transferring => AppFailurePhase::Transferring,
        FfiFailurePhase::Verifying => AppFailurePhase::Verifying,
        FfiFailurePhase::Committing => AppFailurePhase::Committing,
    }
}

fn ffi_failure_code(code: AppFailureCode) -> FfiFailureCode {
    match code {
        AppFailureCode::UserCanceled => FfiFailureCode::UserCanceled,
        AppFailureCode::NetworkLost => FfiFailureCode::NetworkLost,
        AppFailureCode::AuthenticationFailed => FfiFailureCode::AuthenticationFailed,
        AppFailureCode::RoomNotFound => FfiFailureCode::RoomNotFound,
        AppFailureCode::RoomExpired => FfiFailureCode::RoomExpired,
        AppFailureCode::RoomFull => FfiFailureCode::RoomFull,
        AppFailureCode::RoomRateLimited => FfiFailureCode::RoomRateLimited,
        AppFailureCode::RoomUnderAttack => FfiFailureCode::RoomUnderAttack,
        AppFailureCode::EndpointRateLimited => FfiFailureCode::EndpointRateLimited,
        AppFailureCode::IpRateLimited => FfiFailureCode::IpRateLimited,
        AppFailureCode::ServerBusy => FfiFailureCode::ServerBusy,
        AppFailureCode::MalformedJoin => FfiFailureCode::MalformedJoin,
        AppFailureCode::UnsupportedRendezvousVersion | AppFailureCode::UnsupportedVersion => {
            FfiFailureCode::UnsupportedRendezvousVersion
        }
        AppFailureCode::UnsupportedFeature => FfiFailureCode::UnsupportedFeature,
        AppFailureCode::InternalError | AppFailureCode::Internal => FfiFailureCode::InternalError,
        AppFailureCode::SenderSourceUnavailable | AppFailureCode::SourceUnavailable => {
            FfiFailureCode::SenderSourceUnavailable
        }
        AppFailureCode::SenderPermissionLost => FfiFailureCode::SenderPermissionLost,
        AppFailureCode::SenderSourceChanged => FfiFailureCode::SenderSourceChanged,
        AppFailureCode::SenderItemRemoved => FfiFailureCode::SenderItemRemoved,
        AppFailureCode::SenderCanceled => FfiFailureCode::SenderCanceled,
        AppFailureCode::ProtocolOrIntegrityFailure | AppFailureCode::IntegrityFailure => {
            FfiFailureCode::ProtocolOrIntegrityFailure
        }
        AppFailureCode::ReceiverSpaceInsufficient => FfiFailureCode::ReceiverSpaceInsufficient,
        AppFailureCode::ReceiverDestinationDecisionRequired => {
            FfiFailureCode::ReceiverDestinationDecisionRequired
        }
        AppFailureCode::ReceiverDestinationUnavailable | AppFailureCode::DestinationUnavailable => {
            FfiFailureCode::ReceiverDestinationUnavailable
        }
        AppFailureCode::ReceiverSaveFailed => FfiFailureCode::ReceiverSaveFailed,
        AppFailureCode::ReceiverReusedObjectLost => FfiFailureCode::ReceiverReusedObjectLost,
        AppFailureCode::ReceiverFinalizationOutcomeUnknown => {
            FfiFailureCode::ReceiverFinalizationOutcomeUnknown
        }
    }
}

fn ffi_failure_category(category: AppFailureCategory) -> FfiFailureCategory {
    match category {
        AppFailureCategory::User => FfiFailureCategory::User,
        AppFailureCategory::Network => FfiFailureCategory::Network,
        AppFailureCategory::Authentication => FfiFailureCategory::Authentication,
        AppFailureCategory::Permission => FfiFailureCategory::Permission,
        AppFailureCategory::Storage => FfiFailureCategory::Storage,
        AppFailureCategory::Integrity => FfiFailureCategory::Integrity,
        AppFailureCategory::Unsupported => FfiFailureCategory::Unsupported,
        AppFailureCategory::Internal => FfiFailureCategory::Internal,
    }
}

fn ffi_failure_phase(phase: AppFailurePhase) -> FfiFailurePhase {
    match phase {
        AppFailurePhase::Setup => FfiFailurePhase::Setup,
        AppFailurePhase::Pairing => FfiFailurePhase::Pairing,
        AppFailurePhase::Connecting => FfiFailurePhase::Connecting,
        AppFailurePhase::Authenticating => FfiFailurePhase::Authenticating,
        AppFailurePhase::Negotiating => FfiFailurePhase::Negotiating,
        AppFailurePhase::Transferring => FfiFailurePhase::Transferring,
        AppFailurePhase::Verifying => FfiFailurePhase::Verifying,
        AppFailurePhase::Committing => FfiFailurePhase::Committing,
    }
}

fn ffi_failure_origin(origin: AppFailureOrigin) -> FfiFailureOrigin {
    match origin {
        AppFailureOrigin::Local => FfiFailureOrigin::Local,
        AppFailureOrigin::Peer => FfiFailureOrigin::Peer,
        AppFailureOrigin::Unknown => FfiFailureOrigin::Unknown,
    }
}

fn ffi_recovery_action(action: AppRecoveryAction) -> FfiRecoveryAction {
    match action {
        AppRecoveryAction::Retry => FfiRecoveryAction::Retry,
        AppRecoveryAction::Resume => FfiRecoveryAction::Resume,
        AppRecoveryAction::ChooseFolder => FfiRecoveryAction::ChooseFolder,
        AppRecoveryAction::OpenSettings => FfiRecoveryAction::OpenSettings,
        AppRecoveryAction::RePair => FfiRecoveryAction::RePair,
        AppRecoveryAction::None => FfiRecoveryAction::None,
    }
}

fn ffi_failure_outcome(outcome: AppFailureOutcome) -> FfiFailureOutcome {
    match outcome {
        AppFailureOutcome::Canceled => FfiFailureOutcome::Canceled,
        AppFailureOutcome::Failed => FfiFailureOutcome::Failed,
    }
}

fn ffi_failure_session_disposition(
    disposition: AppFailureSessionDisposition,
) -> FfiFailureSessionDisposition {
    match disposition {
        AppFailureSessionDisposition::RetainForRecovery => {
            FfiFailureSessionDisposition::RetainForRecovery
        }
        AppFailureSessionDisposition::Release => FfiFailureSessionDisposition::Release,
    }
}

fn op_err_core(error: impl std::fmt::Display) -> SessionError {
    SessionError::InvalidInput(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::sync::Mutex as StdMutex;

    use envoix_error::{RendezvousCause, TransferCause};

    use super::*;

    fn nearby_request() -> FfiTransferRequest {
        FfiTransferRequest {
            direction: FfiTransferDirection::Send,
            mode: FfiTransferMode::Room,
            peer_descriptor: String::new(),
            invite: String::new(),
            code: String::new(),
            token: String::new(),
            remember_consent: false,
            remembered_credential_ref: String::new(),
            remembered_generation: 0,
            remembered_previous_generation: None,
            broker: String::new(),
            relay: String::new(),
            config_path: String::new(),
            path_policy: FfiPathPolicy::Auto,
            rendezvous: super::super::FfiRendezvousPlan {
                use_room: true,
                use_mdns: true,
                internet_available: true,
            },
        }
    }

    #[derive(Default)]
    struct RecordingObserver {
        failure: StdMutex<Option<FfiTransferFailure>>,
        path_events: StdMutex<Vec<FfiConnectionPathEvent>>,
        stage_timings: StdMutex<Vec<FfiTransferStageTiming>>,
        diagnostics: StdMutex<Vec<String>>,
    }

    impl TransferObserver for RecordingObserver {
        fn on_invite_ready(&self, _invite: String) {}

        fn on_started(&self, _item_count: u32, _total_bytes: u64) {}

        fn on_phase(&self, _phase: FfiManifestV2Phase) {}

        fn on_progress(&self, _transferred: u64, _total: u64) {}

        fn on_completed(&self, _bytes: u64) {}

        fn on_transfer_failed(&self, failure: FfiTransferFailure) {
            *self.failure.lock().expect("failure mutex") = Some(failure);
        }

        fn on_connection_path(&self, event: FfiConnectionPathEvent) {
            self.path_events.lock().unwrap().push(event);
        }

        fn on_stage_timing(&self, event: FfiTransferStageTiming) {
            self.stage_timings.lock().unwrap().push(event);
        }

        fn on_diagnostic(&self, message: String) {
            self.diagnostics.lock().unwrap().push(message);
        }
    }

    struct RejectingVault;

    impl FfiRememberedCredentialVault for RejectingVault {
        fn store_remembered_credential(
            &self,
            _opaque_credential: Vec<u8>,
            _generation: u64,
        ) -> bool {
            false
        }
    }

    fn reported_failure(
        error: &SessionError,
        direction: FfiTransferDirection,
        phase: FfiFailurePhase,
    ) -> FfiTransferFailure {
        let observer = RecordingObserver::default();
        report_v2_failure(&observer, error, direction, phase);
        observer
            .failure
            .lock()
            .expect("failure mutex")
            .clone()
            .expect("reported failure")
    }

    #[test]
    fn room_joining_reports_native_receiver_readiness() {
        assert_eq!(
            pairing_phase(PairingStep::Joining),
            Some(FfiManifestV2Phase::WaitingForPeer)
        );
        assert_eq!(
            pairing_phase(PairingStep::Matched),
            Some(FfiManifestV2Phase::Pairing)
        );
        assert_eq!(
            pairing_phase(PairingStep::Exchanged),
            Some(FfiManifestV2Phase::Pairing)
        );
    }

    #[test]
    fn peer_admission_rejection_stops_route_fallback_without_asking_sender_for_a_folder() {
        let error = SessionError::PeerCause(TransferCause::ReceiverSpaceInsufficient);
        assert!(!can_try_next_send_route(&error));
        assert!(can_try_next_send_route(&SessionError::Transport(
            "lost".into()
        )));
        let failure = reported_failure(
            &error,
            FfiTransferDirection::Send,
            FfiFailurePhase::Transferring,
        );
        assert_eq!(failure.code, FfiFailureCode::ReceiverSpaceInsufficient);
        assert_eq!(failure.phase, FfiFailurePhase::Negotiating);
        assert_eq!(failure.recovery_action, FfiRecoveryAction::Retry);
    }

    #[test]
    fn generic_io_recovery_matches_platform_resume_semantics() {
        let receive = reported_failure(
            &SessionError::Io("write failed".into()),
            FfiTransferDirection::Receive,
            FfiFailurePhase::Transferring,
        );
        assert_eq!(receive.recovery_action, FfiRecoveryAction::Resume);
        let send = reported_failure(
            &SessionError::Io("source unavailable".into()),
            FfiTransferDirection::Send,
            FfiFailurePhase::Transferring,
        );
        assert_eq!(send.recovery_action, FfiRecoveryAction::Retry);
    }

    #[test]
    fn nearby_hybrid_pre_auth_transport_cause_has_a_stable_fallback_marker() {
        let error = SessionError::Cause {
            cause: TransferCause::NearbyHybridPreAuthTransportFailure,
            detail: "custom QUIC dial failed".into(),
        };
        let EnvoixError::Operation { reason } = op_err(error) else {
            panic!("session failures project as operation errors");
        };

        assert_eq!(
            reason,
            "nearby_hybrid_pre_auth_transport_failure: custom QUIC dial failed"
        );
    }

    #[test]
    fn nearby_hybrid_pre_auth_transport_cause_projects_as_connecting_network_failure() {
        let failure = reported_failure(
            &SessionError::Cause {
                cause: TransferCause::NearbyHybridPreAuthTransportFailure,
                detail: "custom QUIC dial failed".into(),
            },
            FfiTransferDirection::Send,
            FfiFailurePhase::Transferring,
        );

        assert_eq!(failure.code, FfiFailureCode::NetworkLost);
        assert_eq!(failure.category, FfiFailureCategory::Network);
        assert_eq!(failure.phase, FfiFailurePhase::Connecting);
        assert!(failure.retryable);
        assert_eq!(failure.recovery_action, FfiRecoveryAction::Resume);
    }

    #[test]
    fn wifi_aware_only_cannot_fall_through_to_a_standard_transfer() {
        let info = crate::envoix_core_info();
        assert_eq!(info.ffi_api_version, 30);
        assert!(
            info.capabilities
                .iter()
                .any(|cap| cap == "wifi_aware_only_data_v1")
        );
        let settings = EnvoixRuntimeSettings::default();
        let mut request = nearby_request();
        request.path_policy = FfiPathPolicy::WifiAwareOnly;
        for direction in [FfiTransferDirection::Send, FfiTransferDirection::Receive] {
            request.direction = direction;
            assert!(transfer_options_for_request(&settings, &request, None).is_err());
            assert!(
                transfer_options_for_request(
                    &settings,
                    &request,
                    Some(envoix_client::api::PathPolicy::Auto)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn nearby_hybrid_rejects_non_room_and_relay_only_requests() {
        let settings = EnvoixRuntimeSettings::default();
        let mut request = nearby_request();
        request.mode = FfiTransferMode::Mdns;
        assert!(nearby_hybrid_room_context(&settings, &request).is_err());

        request = nearby_request();
        request.path_policy = FfiPathPolicy::RelayOnly;
        assert!(nearby_hybrid_room_context(&settings, &request).is_err());

        request = nearby_request();
        request.rendezvous.internet_available = false;
        assert!(nearby_hybrid_room_context(&settings, &request).is_err());
    }

    #[test]
    fn rendezvous_causes_project_without_parsing_diagnostics() {
        let rate_limited = reported_failure(
            &SessionError::Rendezvous {
                cause: RendezvousCause::RoomRateLimited,
                retry_after: Some(5),
            },
            FfiTransferDirection::Send,
            FfiFailurePhase::Setup,
        );
        assert_eq!(rate_limited.code, FfiFailureCode::RoomRateLimited);
        assert!(rate_limited.retryable);
        assert_eq!(rate_limited.recovery_action, FfiRecoveryAction::Retry);

        let exhausted = reported_failure(
            &SessionError::Rendezvous {
                cause: RendezvousCause::RoomUnderAttack,
                retry_after: None,
            },
            FfiTransferDirection::Send,
            FfiFailurePhase::Setup,
        );
        assert_eq!(exhausted.code, FfiFailureCode::RoomUnderAttack);
        assert_eq!(exhausted.recovery_action, FfiRecoveryAction::RePair);
    }

    #[test]
    fn consumed_invitation_failure_requires_repair() {
        let observer = RecordingObserver::default();
        report_v2_failure(
            &observer,
            &SessionError::InvitationConsumed(Box::new(SessionError::Transport(
                "connection lost".into(),
            ))),
            FfiTransferDirection::Send,
            FfiFailurePhase::Transferring,
        );
        let failure = observer
            .failure
            .lock()
            .expect("failure mutex")
            .clone()
            .expect("reported failure");

        assert_eq!(failure.code, FfiFailureCode::NetworkLost);
        assert_eq!(failure.recovery_action, FfiRecoveryAction::RePair);
        assert_eq!(failure.outcome, FfiFailureOutcome::Failed);
        assert_eq!(
            failure.session_disposition,
            FfiFailureSessionDisposition::Release
        );
        assert!(
            failure
                .diagnostic_message
                .contains("one-time invitation was consumed after authentication")
        );
    }

    #[test]
    fn cancellation_outcome_crosses_the_ffi_without_cause_classification() {
        let failure = reported_failure(
            &SessionError::Cancelled,
            FfiTransferDirection::Send,
            FfiFailurePhase::Transferring,
        );

        assert_eq!(failure.code, FfiFailureCode::UserCanceled);
        assert_eq!(failure.outcome, FfiFailureOutcome::Canceled);
        assert_eq!(
            failure.session_disposition,
            FfiFailureSessionDisposition::Release
        );
    }

    #[test]
    fn consumed_invitation_preserves_receiver_save_failure() {
        let observer = RecordingObserver::default();
        report_v2_failure(
            &observer,
            &SessionError::InvitationConsumed(Box::new(SessionError::Cause {
                cause: TransferCause::ReceiverSaveFailed,
                detail: "destination contended".into(),
            })),
            FfiTransferDirection::Send,
            FfiFailurePhase::Transferring,
        );
        let failure = observer
            .failure
            .lock()
            .expect("failure mutex")
            .clone()
            .expect("reported failure");

        assert_eq!(failure.code, FfiFailureCode::ReceiverSaveFailed);
        assert_eq!(failure.category, FfiFailureCategory::Storage);
        assert_eq!(failure.phase, FfiFailurePhase::Committing);
        assert_eq!(failure.recovery_action, FfiRecoveryAction::RePair);
    }

    #[test]
    fn consumed_invitation_does_not_make_integrity_failure_retryable() {
        let observer = RecordingObserver::default();
        report_v2_failure(
            &observer,
            &SessionError::InvitationConsumed(Box::new(SessionError::Protocol(
                "bad digest".into(),
            ))),
            FfiTransferDirection::Send,
            FfiFailurePhase::Verifying,
        );
        let failure = observer
            .failure
            .lock()
            .expect("failure mutex")
            .clone()
            .expect("reported failure");

        assert_eq!(failure.code, FfiFailureCode::ProtocolOrIntegrityFailure);
        assert!(!failure.retryable);
        assert_eq!(failure.recovery_action, FfiRecoveryAction::None);
    }

    #[test]
    fn authentication_milestone_precedes_credential_persistence() {
        let authentication = NativeAuthentication::rotation(Arc::new(RejectingVault), vec![1], 1);

        let result = authentication.on_authenticated(AuthenticationOutcome {
            remember_secret: None,
        });

        assert!(matches!(&result, Err(SessionError::Storage(_))));
        assert!(authentication.authenticated());
        assert!(!authentication.persisted());
        assert!(
            (RememberedAttemptOutcome {
                succeeded: result.is_ok(),
                authenticated: authentication.authenticated(),
                canceled: false,
            })
            .should_stop_fallback()
        );
    }

    #[test]
    fn connection_path_projection_classifies_without_endpoint_details() {
        let direct = DataPath::Direct {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42)), 4242),
        };
        let direct_v6 = DataPath::Direct {
            addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 4242),
        };
        let relay = DataPath::Relay {
            url: "https://sensitive-relay.example".into(),
        };
        let wifi_aware = DataPath::WifiAware;
        let other = DataPath::Other {
            description: "sensitive transport details".into(),
        };

        let projections = [
            project_connection_path(&direct, FfiConnectionPathEventKind::Selected),
            project_connection_path(&direct_v6, FfiConnectionPathEventKind::Changed),
            project_connection_path(&relay, FfiConnectionPathEventKind::Changed),
            project_connection_path(&wifi_aware, FfiConnectionPathEventKind::Changed),
            project_connection_path(&other, FfiConnectionPathEventKind::Changed),
        ];

        assert_eq!(projections[0].path_kind, FfiDataPathKind::DirectIpv4);
        assert_eq!(
            projections[0].event_kind,
            FfiConnectionPathEventKind::Selected
        );
        assert_eq!(projections[1].path_kind, FfiDataPathKind::DirectIpv6);
        assert_eq!(projections[2].path_kind, FfiDataPathKind::Relay);
        assert_eq!(projections[3].path_kind, FfiDataPathKind::WifiAware);
        assert_eq!(projections[4].path_kind, FfiDataPathKind::Other);
        let rendered = format!("{projections:?}");
        assert!(!rendered.contains("198.51.100.42"));
        assert!(!rendered.contains("sensitive-relay.example"));
        assert!(!rendered.contains("sensitive transport details"));
    }

    #[test]
    fn native_events_forward_selected_and_changed_paths() {
        let observer = Arc::new(RecordingObserver::default());
        let sink = NativeSessionEvents {
            observer: observer.clone(),
        };

        sink.on_event(TransferEvent::Connected {
            path: DataPath::Relay {
                url: "https://relay.example".into(),
            },
        });
        sink.on_event(TransferEvent::PathChanged {
            path: DataPath::Direct {
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443),
            },
        });

        assert_eq!(
            *observer.path_events.lock().unwrap(),
            vec![
                FfiConnectionPathEvent {
                    path_kind: FfiDataPathKind::Relay,
                    event_kind: FfiConnectionPathEventKind::Selected,
                },
                FfiConnectionPathEvent {
                    path_kind: FfiDataPathKind::DirectIpv4,
                    event_kind: FfiConnectionPathEventKind::Changed,
                },
            ]
        );
        let diagnostics = observer.diagnostics.lock().unwrap().join("\n");
        assert!(diagnostics.contains("Relay"));
        assert!(diagnostics.contains("Direct"));
        assert!(!diagnostics.contains("relay.example"));
        assert!(!diagnostics.contains("127.0.0.1"));
    }

    #[test]
    fn native_events_project_stage_timing_without_transport_details() {
        let observer = Arc::new(RecordingObserver::default());
        let sink = NativeSessionEvents {
            observer: observer.clone(),
        };

        sink.on_event(TransferEvent::StageTiming {
            transfer_id: Some(envoix_types::TransferId::new("job-17")),
            direction: CoreTransferDirection::Receive,
            attempt_id: 23,
            stage: TransferStage::FirstPayload,
            elapsed_us: 41_000,
            delta_us: 7_000,
        });

        assert_eq!(
            *observer.stage_timings.lock().unwrap(),
            vec![FfiTransferStageTiming {
                stage: FfiTransferStage::FirstPayload,
                direction: FfiTransferDirection::Receive,
                attempt_id: 23,
                transfer_id: Some("job-17".into()),
                elapsed_us: 41_000,
                delta_us: 7_000,
            }]
        );
        assert!(observer.diagnostics.lock().unwrap().is_empty());
    }
}
