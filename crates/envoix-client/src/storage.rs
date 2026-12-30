//! Durable, non-secret Engine state owned by one process.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::model::{RelationshipId, RelationshipState, RoomState, TransferState};
use crate::ports::PlatformPortError;
use crate::product::InboxItem;
use crate::snapshot::EngineSnapshot;

pub const ENGINE_STATE_SCHEMA_VERSION: u16 = 2;
pub const MAX_ENGINE_STATE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_DURABLE_ENTITIES: usize = 1_000;

const ENGINE_STATE_FILE: &str = "engine-state-v2.json";
const PREVIOUS_ENGINE_STATE_FILE: &str = "engine-state-v2.previous.json";
const ENGINE_LOCK_FILE: &str = "engine.lock";
const LEGACY_ENGINE_STATE_FILES: &[&str] =
    &["engine-state-v1.json", "engine-state-v1.previous.json"];
const LEGACY_PRODUCT_STATE_FILE: &str = "product/product-state-v1.json";
const MAX_REFERENCE_BYTES: usize = 128;
const MAX_LABEL_CHARS: usize = 256;
const MAX_ENDPOINT_BYTES: usize = 2_048;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_RELATIONSHIP_TRANSACTION_ID_BYTES: usize = 128;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum RelationshipConfirmation {
    #[default]
    Confirmed,
    AwaitingPeerCommit {
        transaction_id: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousRelationshipRoute {
    pub broker: String,
    pub relay: Option<String>,
    pub revision: u64,
    pub usable_until_unix_seconds: u64,
}

impl PreviousRelationshipRoute {
    fn validate(&self, current_revision: u64) -> Result<(), EngineStoreError> {
        validate_endpoint("previous relationship broker", &self.broker)?;
        if let Some(relay) = &self.relay {
            validate_endpoint("previous relationship relay", relay)?;
        }
        if self.revision >= current_revision {
            return Err(invalid(
                "previous Relationship route revision must precede the active revision",
            ));
        }
        if self.usable_until_unix_seconds == 0 {
            return Err(invalid(
                "previous Relationship route needs a bounded recovery deadline",
            ));
        }
        Ok(())
    }
}

impl RelationshipConfirmation {
    pub fn needs_repair(&self) -> bool {
        matches!(self, Self::AwaitingPeerCommit { .. })
    }

    pub fn transaction_id(&self) -> Option<&str> {
        match self {
            Self::Confirmed => None,
            Self::AwaitingPeerCommit { transaction_id } => Some(transaction_id),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), EngineStoreError> {
        if let Self::AwaitingPeerCommit { transaction_id } = self
            && (transaction_id.is_empty()
                || transaction_id.len() > MAX_RELATIONSHIP_TRANSACTION_ID_BYTES
                || !transaction_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
        {
            return Err(invalid(
                "Relationship confirmation has an invalid transaction id",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum EngineStoreError {
    #[error("Engine state directory is already owned: {directory}")]
    AlreadyOwned { directory: PathBuf },
    #[error("Engine state is {actual} bytes; maximum is {maximum} bytes")]
    StateTooLarge { actual: u64, maximum: u64 },
    #[error("unsupported Engine state schema {actual}; expected {expected}")]
    UnsupportedSchema { expected: u16, actual: u16 },
    #[error(
        "unsupported legacy state at {path}; v0.3 requires fresh Engine state and re-pairing (received Inbox files are not removed)"
    )]
    UnsupportedLegacyState { path: PathBuf },
    #[error("invalid Engine state: {0}")]
    InvalidState(String),
    #[error("remembered Relationship credential is missing from the secure vault")]
    MissingVaultCredential,
    #[error("decode Engine state: {0}")]
    Decode(#[source] serde_json::Error),
    #[error(transparent)]
    PlatformPort(#[from] PlatformPortError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EngineStoreOrigin {
    Empty,
    Current,
    RecoveredPrevious,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct VaultReference(String);

impl VaultReference {
    pub fn parse(value: impl Into<String>) -> Result<Self, EngineStoreError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_REFERENCE_BYTES
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(invalid(
                "vault reference is not a bounded opaque identifier",
            ));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for VaultReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VaultReference(<redacted>)")
    }
}

impl<'de> Deserialize<'de> for VaultReference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::parse(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DurableRelationship {
    pub vault_reference: Option<VaultReference>,
    pub broker: String,
    pub relay: Option<String>,
    #[serde(default)]
    pub confirmation: RelationshipConfirmation,
    #[serde(default)]
    pub route_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_route: Option<PreviousRelationshipRoute>,
    #[serde(default)]
    pub route_confirmation: RelationshipConfirmation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_route_transaction_id: Option<String>,
}

impl DurableRelationship {
    pub fn validate(&self, state: RelationshipState) -> Result<(), EngineStoreError> {
        validate_endpoint("relationship broker", &self.broker)?;
        if let Some(relay) = &self.relay {
            validate_endpoint("relationship relay", relay)?;
        }
        self.confirmation.validate()?;
        self.route_confirmation.validate()?;
        if let Some(transaction_id) = &self.last_route_transaction_id {
            RelationshipConfirmation::AwaitingPeerCommit {
                transaction_id: transaction_id.clone(),
            }
            .validate()?;
        }
        if let Some(previous) = &self.previous_route {
            previous.validate(self.route_revision)?;
        }
        if self.route_confirmation.needs_repair() && self.previous_route.is_none() {
            return Err(invalid(
                "unconfirmed Relationship route has no recovery route",
            ));
        }
        if self.route_revision == 0
            && (self.previous_route.is_some() || self.last_route_transaction_id.is_some())
        {
            return Err(invalid(
                "initial Relationship route cannot contain migration recovery state",
            ));
        }
        if self.route_revision > 0
            && (self.previous_route.is_none() || self.last_route_transaction_id.is_none())
        {
            return Err(invalid(
                "migrated Relationship route is missing recovery metadata",
            ));
        }
        if let RelationshipConfirmation::AwaitingPeerCommit { transaction_id } =
            &self.route_confirmation
            && self.last_route_transaction_id.as_deref() != Some(transaction_id)
        {
            return Err(invalid(
                "Relationship route repair transaction does not match its migration",
            ));
        }
        match state {
            RelationshipState::Trusted if self.vault_reference.is_none() => {
                Err(invalid("trusted relationship has no vault reference"))
            }
            RelationshipState::Revoked if self.vault_reference.is_some() => {
                Err(invalid("revoked relationship retains a vault reference"))
            }
            RelationshipState::Trusted | RelationshipState::Revoked => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineState {
    schema_version: u16,
    pub snapshot: EngineSnapshot,
    pub durable_relationships: BTreeMap<RelationshipId, DurableRelationship>,
    pub inbox: Vec<InboxItem>,
}

impl Default for EngineState {
    fn default() -> Self {
        Self {
            schema_version: ENGINE_STATE_SCHEMA_VERSION,
            snapshot: EngineSnapshot::new(),
            durable_relationships: BTreeMap::new(),
            inbox: Vec::new(),
        }
    }
}

impl EngineState {
    pub fn schema_version(&self) -> u16 {
        self.schema_version
    }

    pub fn validate(&self) -> Result<(), EngineStoreError> {
        if self.schema_version != ENGINE_STATE_SCHEMA_VERSION {
            return Err(EngineStoreError::UnsupportedSchema {
                expected: ENGINE_STATE_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.snapshot
            .validate_contract()
            .map_err(|error| invalid(error.to_string()))?;
        validate_entity_count("devices", self.snapshot.devices.len())?;
        validate_entity_count("relationships", self.snapshot.relationships.len())?;
        validate_entity_count("rooms", self.snapshot.rooms.len())?;
        validate_entity_count("transfers", self.snapshot.transfers.len())?;
        validate_entity_count("Inbox", self.inbox.len())?;
        validate_entity_count("durable relationships", self.durable_relationships.len())?;

        for (device_id, device) in &self.snapshot.devices {
            if device_id != &device.id {
                return Err(invalid(format!(
                    "device map key {device_id} does not match its record"
                )));
            }
            validate_text("device display name", &device.display_name, MAX_LABEL_CHARS)?;
        }

        for (relationship_id, relationship) in &self.snapshot.relationships {
            if relationship_id != &relationship.id {
                return Err(invalid(format!(
                    "relationship map key {relationship_id} does not match its record"
                )));
            }
            if !self.snapshot.devices.contains_key(&relationship.device_id) {
                return Err(invalid(format!(
                    "relationship {relationship_id} references a missing device"
                )));
            }
            let durable = self
                .durable_relationships
                .get(relationship_id)
                .ok_or_else(|| {
                    invalid(format!(
                        "relationship {relationship_id} has no durable metadata"
                    ))
                })?;
            durable
                .validate(relationship.state)
                .map_err(|error| invalid(format!("relationship {relationship_id}: {error}")))?;
        }
        for relationship_id in self.durable_relationships.keys() {
            if !self.snapshot.relationships.contains_key(relationship_id) {
                return Err(invalid(format!(
                    "durable relationship {relationship_id} has no application record"
                )));
            }
        }

        for (room_id, room) in &self.snapshot.rooms {
            if room_id != &room.id {
                return Err(invalid(format!(
                    "Room map key {room_id} does not match its record"
                )));
            }
            if let Some(relationship_id) = &room.relationship_id
                && !self.snapshot.relationships.contains_key(relationship_id)
            {
                return Err(invalid(format!(
                    "Room {room_id} references a missing relationship"
                )));
            }
            if let Some(replacement_id) = &room.replacement_room_id
                && !self.snapshot.rooms.contains_key(replacement_id)
            {
                return Err(invalid(format!(
                    "Room {room_id} references a missing replacement"
                )));
            }
            match room.state {
                RoomState::Closed if room.close_reason.is_none() => {
                    return Err(invalid(format!(
                        "closed Room {room_id} has no close reason"
                    )));
                }
                RoomState::Connecting | RoomState::Authenticating | RoomState::Connected
                    if room.close_reason.is_some() =>
                {
                    return Err(invalid(format!("open Room {room_id} has a close reason")));
                }
                RoomState::Connecting
                | RoomState::Authenticating
                | RoomState::Connected
                | RoomState::Closed => {}
            }
        }

        for (transfer_id, transfer) in &self.snapshot.transfers {
            if transfer_id != &transfer.id {
                return Err(invalid(format!(
                    "Transfer map key {transfer_id} does not match its record"
                )));
            }
            if !self
                .snapshot
                .relationships
                .contains_key(&transfer.relationship_id)
            {
                return Err(invalid(format!(
                    "Transfer {transfer_id} references a missing relationship"
                )));
            }
            if let Some(room_id) = &transfer.room_id
                && !self.snapshot.rooms.contains_key(room_id)
            {
                return Err(invalid(format!(
                    "Transfer {transfer_id} references a missing Room"
                )));
            }
            if transfer.transferred_bytes > transfer.total_bytes {
                return Err(invalid(format!(
                    "Transfer {transfer_id} progress exceeds its total"
                )));
            }
            if (transfer.state == TransferState::Failed) != transfer.failure.is_some() {
                return Err(invalid(format!(
                    "Transfer {transfer_id} failure does not match its state"
                )));
            }
            if (transfer.state == TransferState::Rejected) != transfer.rejection.is_some() {
                return Err(invalid(format!(
                    "Transfer {transfer_id} rejection does not match its state"
                )));
            }
        }

        let mut inbox_ids = BTreeSet::new();
        for item in &self.inbox {
            validate_identifier_text("Inbox item ID", &item.id)?;
            validate_identifier_text("Inbox sender device ID", &item.from_device_id)?;
            validate_text(
                "Inbox sender label",
                &item.from_device_label,
                MAX_LABEL_CHARS,
            )?;
            if item.roots.len() > 3 {
                return Err(invalid(format!(
                    "Inbox item {} has more than three roots",
                    item.id
                )));
            }
            if u64::try_from(item.roots.len()).unwrap_or(u64::MAX)
                > u64::from(item.file_count) + u64::from(item.directory_count)
            {
                return Err(invalid(format!(
                    "Inbox item {} has more roots than items",
                    item.id
                )));
            }
            for root in &item.roots {
                validate_text("Inbox root name", &root.name, MAX_LABEL_CHARS)?;
                validate_text_bytes("Inbox root path", &root.path, MAX_PATH_BYTES)?;
            }
            if !inbox_ids.insert(&item.id) {
                return Err(invalid(format!("duplicate Inbox item {}", item.id)));
            }
        }

        Ok(())
    }
}

pub struct EngineStore {
    directory: PathBuf,
    state: EngineState,
    origin: EngineStoreOrigin,
    has_current_snapshot: bool,
    _owner_lock: File,
}

impl EngineStore {
    pub fn open(directory: impl Into<PathBuf>) -> Result<Self, EngineStoreError> {
        let directory = directory.into();
        create_private_directory(&directory)?;
        let owner_lock = acquire_owner_lock(&directory)?;
        let current_path = directory.join(ENGINE_STATE_FILE);
        let previous_path = directory.join(PREVIOUS_ENGINE_STATE_FILE);

        let loaded_current = load_state(&current_path);
        let (mut state, origin, has_current_snapshot) = match loaded_current {
            Ok(Some(state)) => (state, EngineStoreOrigin::Current, true),
            Ok(None) => match load_state(&previous_path)? {
                Some(state) => (state, EngineStoreOrigin::RecoveredPrevious, false),
                None => (EngineState::default(), EngineStoreOrigin::Empty, false),
            },
            Err(error) if error.allows_previous_recovery() => match load_state(&previous_path) {
                Ok(Some(state)) => (state, EngineStoreOrigin::RecoveredPrevious, false),
                Ok(None) | Err(_) => return Err(error),
            },
            Err(error) => return Err(error),
        };

        if origin == EngineStoreOrigin::Empty {
            reject_legacy_state(&directory)?;
        }
        // Older snapshots may still retain a retry for a revoked device. Project
        // the same result as a live revocation before the outbox sweeps its files.
        state.snapshot.retire_revoked_retries();

        Ok(Self {
            directory,
            state,
            origin,
            has_current_snapshot,
            _owner_lock: owner_lock,
        })
    }

    pub fn origin(&self) -> EngineStoreOrigin {
        self.origin
    }

    pub fn state(&self) -> &EngineState {
        &self.state
    }

    pub fn replace(&mut self, state: EngineState) -> Result<(), EngineStoreError> {
        state.validate()?;
        let bytes = encode_state(&state)?;
        if self.has_current_snapshot {
            let previous = encode_state(&self.state)?;
            write_atomic(&self.directory, PREVIOUS_ENGINE_STATE_FILE, &previous)?;
        }

        let target = self.directory.join(ENGINE_STATE_FILE);
        if let Err(error) = write_atomic(&self.directory, ENGINE_STATE_FILE, &bytes) {
            if load_state(&target).ok().flatten().as_ref() == Some(&state) {
                self.state = state;
                self.origin = EngineStoreOrigin::Current;
                self.has_current_snapshot = true;
            }
            return Err(error);
        }
        self.state = state;
        self.origin = EngineStoreOrigin::Current;
        self.has_current_snapshot = true;
        Ok(())
    }
}

impl EngineStoreError {
    fn allows_previous_recovery(&self) -> bool {
        matches!(
            self,
            Self::StateTooLarge { .. } | Self::InvalidState(_) | Self::Decode(_)
        )
    }
}

#[derive(Deserialize)]
struct SchemaHeader {
    schema_version: u16,
}

fn load_state(path: &Path) -> Result<Option<EngineState>, EngineStoreError> {
    let Some(bytes) = read_bounded_file(path)? else {
        return Ok(None);
    };
    let header: SchemaHeader = serde_json::from_slice(&bytes).map_err(EngineStoreError::Decode)?;
    if header.schema_version != ENGINE_STATE_SCHEMA_VERSION {
        return Err(EngineStoreError::UnsupportedSchema {
            expected: ENGINE_STATE_SCHEMA_VERSION,
            actual: header.schema_version,
        });
    }
    let state: EngineState = serde_json::from_slice(&bytes).map_err(EngineStoreError::Decode)?;
    state.validate()?;
    Ok(Some(state))
}

fn reject_legacy_state(directory: &Path) -> Result<(), EngineStoreError> {
    for relative in LEGACY_ENGINE_STATE_FILES
        .iter()
        .copied()
        .chain(std::iter::once(LEGACY_PRODUCT_STATE_FILE))
    {
        let path = directory.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(EngineStoreError::UnsupportedLegacyState { path }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn read_bounded_file(path: &Path) -> Result<Option<Vec<u8>>, EngineStoreError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let length = file.metadata()?.len();
    if length > MAX_ENGINE_STATE_BYTES {
        return Err(EngineStoreError::StateTooLarge {
            actual: length,
            maximum: MAX_ENGINE_STATE_BYTES,
        });
    }
    let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
    file.take(MAX_ENGINE_STATE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_ENGINE_STATE_BYTES {
        return Err(EngineStoreError::StateTooLarge {
            actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            maximum: MAX_ENGINE_STATE_BYTES,
        });
    }
    Ok(Some(bytes))
}

fn encode_state(state: &EngineState) -> Result<Vec<u8>, EngineStoreError> {
    let bytes = serde_json::to_vec_pretty(state).map_err(EngineStoreError::Decode)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_ENGINE_STATE_BYTES {
        return Err(EngineStoreError::StateTooLarge {
            actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            maximum: MAX_ENGINE_STATE_BYTES,
        });
    }
    Ok(bytes)
}

fn acquire_owner_lock(directory: &Path) -> Result<File, EngineStoreError> {
    let path = directory.join(ENGINE_LOCK_FILE);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;

    // Rust 1.96's File::try_lock always reports Unsupported on Android.
    // Use the same nonblocking flock on Android and Linux, and keep this
    // descriptor open for the lifetime of the store.
    #[cfg(any(target_os = "android", target_os = "linux"))]
    let locked = rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(io::Error::from);
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    let locked = file.try_lock().map_err(io::Error::from);
    match locked {
        Ok(()) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(EngineStoreError::AlreadyOwned {
                directory: directory.to_path_buf(),
            })
        }
        Err(error) => Err(error.into()),
    }
}

fn write_atomic(directory: &Path, target_name: &str, bytes: &[u8]) -> Result<(), EngineStoreError> {
    create_private_directory(directory)?;
    let temporary = temporary_path(directory, target_name)?;
    let target = directory.join(target_name);
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        replace_file(&temporary, &target)?;
        #[cfg(unix)]
        {
            fs::set_permissions(&target, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            File::open(directory)?.sync_all()?;
        }
        Ok::<(), io::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(Into::into)
}

fn temporary_path(directory: &Path, target_name: &str) -> Result<PathBuf, EngineStoreError> {
    let mut nonce = [0_u8; 12];
    getrandom::fill(&mut nonce).map_err(|error| {
        io::Error::other(format!("temporary name entropy unavailable: {error}"))
    })?;
    Ok(directory.join(format!(
        ".{target_name}.{}.tmp",
        URL_SAFE_NO_PAD.encode(nonce)
    )))
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(temporary: &Path, target: &Path) -> io::Result<()> {
    fs::rename(temporary, target)
}

#[cfg(windows)]
fn replace_file(temporary: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let temporary = temporary
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let target = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // SAFETY: both pointers reference live, NUL-terminated UTF-16 buffers for
    // the duration of the call. Windows exposes replace-existing plus
    // write-through semantics only through this system API.
    let result = unsafe {
        MoveFileExW(
            temporary.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn validate_entity_count(name: &str, count: usize) -> Result<(), EngineStoreError> {
    if count > MAX_DURABLE_ENTITIES {
        return Err(invalid(format!(
            "{name} has {count} records; maximum is {MAX_DURABLE_ENTITIES}"
        )));
    }
    Ok(())
}

fn validate_endpoint(name: &str, value: &str) -> Result<(), EngineStoreError> {
    validate_text_bytes(name, value, MAX_ENDPOINT_BYTES)
}

fn validate_identifier_text(name: &str, value: &str) -> Result<(), EngineStoreError> {
    if value.is_empty()
        || value.len() > MAX_REFERENCE_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(invalid(format!("{name} is not a bounded identifier")));
    }
    Ok(())
}

fn validate_text(name: &str, value: &str, max_chars: usize) -> Result<(), EngineStoreError> {
    if value.trim().is_empty()
        || value.chars().count() > max_chars
        || value.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "{name} must contain 1 to {max_chars} visible characters"
        )));
    }
    Ok(())
}

fn validate_text_bytes(name: &str, value: &str, max_bytes: usize) -> Result<(), EngineStoreError> {
    if value.trim().is_empty() || value.len() > max_bytes || value.chars().any(char::is_control) {
        return Err(invalid(format!(
            "{name} must contain 1 to {max_bytes} visible bytes"
        )));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> EngineStoreError {
    EngineStoreError::InvalidState(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::DesktopCredentialStore;
    use crate::model::{
        ContentId, Device, DeviceId, Relationship, Transfer, TransferDirection, TransferId,
    };

    fn durable_state(transferred_bytes: u64) -> EngineState {
        let device_id = DeviceId::parse("device_test").unwrap();
        let relationship_id = RelationshipId::parse("relationship_test").unwrap();
        let transfer_id = TransferId::parse("transfer_test").unwrap();
        let mut state = EngineState::default();
        state.snapshot.devices.insert(
            device_id.clone(),
            Device {
                id: device_id.clone(),
                display_name: "Test device".into(),
            },
        );
        state.snapshot.relationships.insert(
            relationship_id.clone(),
            Relationship {
                id: relationship_id.clone(),
                device_id,
                generation: 2,
                previous_generation: Some(1),
                state: RelationshipState::Trusted,
            },
        );
        state.durable_relationships.insert(
            relationship_id.clone(),
            DurableRelationship {
                vault_reference: Some(VaultReference::parse("vault_test").unwrap()),
                broker: "broker.invalid:8445".into(),
                relay: Some("https://relay.invalid".into()),
                confirmation: RelationshipConfirmation::Confirmed,
                route_revision: 0,
                previous_route: None,
                route_confirmation: RelationshipConfirmation::Confirmed,
                last_route_transaction_id: None,
            },
        );
        state.snapshot.transfers.insert(
            transfer_id.clone(),
            Transfer {
                id: transfer_id,
                relationship_id,
                room_id: None,
                content_id: ContentId::parse("content_test").unwrap(),
                direction: TransferDirection::Send,
                state: TransferState::Transferring,
                transferred_bytes,
                total_bytes: 100,
                failure: None,
                rejection: None,
            },
        );
        state
    }

    #[test]
    fn revoked_send_loses_stale_retry_on_load_without_rewriting_history() {
        use crate::model::{FailureCode, FailurePhase, RecoveryAction, TransferFailure};

        let directory = tempfile::tempdir().unwrap();
        let mut state = durable_state(42);
        let transfer = state.snapshot.transfers.values_mut().next().unwrap();
        transfer.state = TransferState::Failed;
        transfer.failure = Some(TransferFailure {
            code: FailureCode::NetworkLost,
            phase: FailurePhase::Transferring,
            retryable: true,
            recovery_action: RecoveryAction::Resume,
        });
        state
            .snapshot
            .relationships
            .values_mut()
            .next()
            .unwrap()
            .state = RelationshipState::Revoked;
        state
            .durable_relationships
            .values_mut()
            .next()
            .unwrap()
            .vault_reference = None;
        let file = directory.path().join(ENGINE_STATE_FILE);
        let bytes = encode_state(&state).unwrap();
        fs::write(&file, &bytes).unwrap();
        let store = EngineStore::open(directory.path()).unwrap();
        let transfer = store.state().snapshot.transfers.values().next().unwrap();
        assert_eq!(transfer.transferred_bytes, 42);
        let failure = transfer.failure.as_ref().unwrap();
        assert_eq!(failure.code, FailureCode::NetworkLost);
        assert!(!failure.retryable);
        assert_eq!(failure.recovery_action, RecoveryAction::None);
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }

    #[test]
    fn pre_confirmation_schema_two_relationship_defaults_to_confirmed() {
        let durable: DurableRelationship = serde_json::from_value(serde_json::json!({
            "vault_reference": "vault_test",
            "broker": "broker.invalid:8445",
            "relay": null
        }))
        .unwrap();

        assert_eq!(durable.confirmation, RelationshipConfirmation::Confirmed);
        durable.validate(RelationshipState::Trusted).unwrap();
    }

    #[test]
    fn relationship_confirmation_rejects_unbounded_or_unsafe_transaction_ids() {
        for transaction_id in [
            "",
            "contains spaces",
            &"x".repeat(MAX_RELATIONSHIP_TRANSACTION_ID_BYTES + 1),
        ] {
            assert!(
                RelationshipConfirmation::AwaitingPeerCommit {
                    transaction_id: transaction_id.to_string(),
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn active_transfer_and_relationship_survive_restart_without_secret_material() {
        let directory = tempfile::tempdir().unwrap();
        DesktopCredentialStore::new(directory.path().join("vault"))
            .put("vault_test", b"actual-secret")
            .unwrap();
        let mut store = EngineStore::open(directory.path()).unwrap();
        let state = durable_state(42);
        store.replace(state.clone()).unwrap();
        drop(store);

        let bytes = fs::read(directory.path().join(ENGINE_STATE_FILE)).unwrap();
        assert!(
            !bytes
                .windows(b"actual-secret".len())
                .any(|window| window == b"actual-secret")
        );
        let reopened = EngineStore::open(directory.path()).unwrap();
        assert_eq!(reopened.origin(), EngineStoreOrigin::Current);
        assert_eq!(reopened.state(), &state);
    }

    #[test]
    fn a_second_owner_cannot_open_the_same_state_directory() {
        let directory = tempfile::tempdir().unwrap();
        let owner = EngineStore::open(directory.path()).unwrap();
        let error = EngineStore::open(directory.path()).err().unwrap();
        assert!(matches!(error, EngineStoreError::AlreadyOwned { .. }));
        drop(owner);
        EngineStore::open(directory.path()).unwrap();
    }

    #[test]
    fn corrupt_current_state_recovers_the_last_known_good_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(directory.path()).unwrap();
        let previous = durable_state(10);
        store.replace(previous.clone()).unwrap();
        store.replace(durable_state(20)).unwrap();
        drop(store);
        fs::write(directory.path().join(ENGINE_STATE_FILE), b"{truncated").unwrap();

        let recovered = EngineStore::open(directory.path()).unwrap();
        assert_eq!(recovered.origin(), EngineStoreOrigin::RecoveredPrevious);
        assert_eq!(recovered.state(), &previous);
    }

    #[test]
    fn invalid_references_are_rejected_before_activation() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(directory.path()).unwrap();
        let mut state = durable_state(42);
        state.durable_relationships.clear();

        let error = store.replace(state).unwrap_err();
        assert!(matches!(error, EngineStoreError::InvalidState(_)));
        assert_eq!(store.state(), &EngineState::default());
        assert!(!directory.path().join(ENGINE_STATE_FILE).exists());
    }

    #[test]
    fn unsupported_schema_does_not_silently_fall_back() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(directory.path()).unwrap();
        store.replace(durable_state(10)).unwrap();
        store.replace(durable_state(20)).unwrap();
        drop(store);

        let target = directory.path().join(ENGINE_STATE_FILE);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        value["schema_version"] = serde_json::json!(3);
        fs::write(&target, serde_json::to_vec(&value).unwrap()).unwrap();

        let error = EngineStore::open(directory.path()).err().unwrap();
        assert!(matches!(
            error,
            EngineStoreError::UnsupportedSchema { actual: 3, .. }
        ));
    }

    #[test]
    fn oversized_state_is_rejected_before_reading_it() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join(ENGINE_STATE_FILE);
        File::create(&target)
            .unwrap()
            .set_len(MAX_ENGINE_STATE_BYTES + 1)
            .unwrap();

        let error = EngineStore::open(directory.path()).err().unwrap();
        assert!(matches!(
            error,
            EngineStoreError::StateTooLarge {
                actual,
                maximum: MAX_ENGINE_STATE_BYTES
            } if actual == MAX_ENGINE_STATE_BYTES + 1
        ));
    }

    #[test]
    fn vault_references_are_validated_and_redacted() {
        assert!(VaultReference::parse("../credential").is_err());
        let reference = VaultReference::parse("credential_1").unwrap();
        assert_eq!(reference.as_str(), "credential_1");
        assert_eq!(format!("{reference:?}"), "VaultReference(<redacted>)");
    }

    #[test]
    fn empty_fixture_freezes_schema_two() {
        let fixture = include_bytes!("../../../tests/fixtures/v0.3/engine-state-v2.json");
        let state: EngineState = serde_json::from_slice(fixture).unwrap();
        state.validate().unwrap();
        assert_eq!(state, EngineState::default());
        assert_eq!(serde_json::to_value(state).unwrap()["schema_version"], 2);
        assert_eq!(crate::APPLICATION_CONTRACT_VERSION, 6);
    }

    #[test]
    fn legacy_engine_state_is_rejected_without_rewriting_it() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = include_bytes!("../../../tests/fixtures/v0.3/engine-state-v1.json");
        let path = directory.path().join("engine-state-v1.json");
        fs::write(&path, fixture).unwrap();

        let error = EngineStore::open(directory.path()).err().unwrap();

        assert!(matches!(
            error,
            EngineStoreError::UnsupportedLegacyState { path: error_path } if error_path == path
        ));
        assert_eq!(fs::read(path).unwrap(), fixture);
    }

    #[test]
    fn current_state_ignores_residual_legacy_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(directory.path()).unwrap();
        store.replace(EngineState::default()).unwrap();
        drop(store);
        fs::write(directory.path().join("engine-state-v1.json"), b"legacy").unwrap();

        let reopened = EngineStore::open(directory.path()).unwrap();

        assert_eq!(reopened.origin(), EngineStoreOrigin::Current);
        assert_eq!(reopened.state(), &EngineState::default());
    }

    #[cfg(unix)]
    #[test]
    fn state_files_and_lock_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(directory.path()).unwrap();
        store.replace(EngineState::default()).unwrap();
        assert_eq!(
            fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in [ENGINE_LOCK_FILE, ENGINE_STATE_FILE] {
            assert_eq!(
                fs::metadata(directory.path().join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn owner_lock_interoperates_with_a_separately_opened_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(ENGINE_LOCK_FILE);
        let owner = EngineStore::open(directory.path()).unwrap();
        let independent = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        assert!(matches!(
            independent.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(owner);
        independent.try_lock().unwrap();
        assert!(matches!(
            EngineStore::open(directory.path()),
            Err(EngineStoreError::AlreadyOwned { .. })
        ));
        drop(independent);
        EngineStore::open(directory.path()).unwrap();
    }
}
