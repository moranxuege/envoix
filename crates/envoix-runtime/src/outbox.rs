use super::*;

pub(super) const TRANSFER_STATE: &str = "outbox/transfer-state-v2";
pub(super) const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

fn jobs(runtime: &AgentRuntime) -> PathBuf {
    runtime.config.state_directory.join("outbox/jobs")
}

fn job_path(runtime: &AgentRuntime, transfer: &Transfer) -> Option<PathBuf> {
    if transfer.direction != TransferDirection::Send {
        return None;
    }
    let id = agent_job_id(&transfer.content_id).ok()?;
    Some(api::TransferJobStore::new(jobs(runtime)).job_path(id))
}

pub(super) async fn enqueue(
    runtime: &AgentRuntime,
    recipient: &RememberedDeviceRecord,
    job: api::CanonicalTransferJob,
) -> Result<Transfer> {
    let (content_id, transfer_id) = agent_transfer_ids(&job)?;
    let bytes = job.inventory_summary().total_plaintext_bytes;
    let store = api::TransferJobStore::new(jobs(runtime));
    let path = store.job_path(job.job_id());
    store.seal_for_outbox(job).await?;
    let result = lock(&runtime.store).and_then(|mut state| {
        Ok(state.create_transfer(recipient.id(), transfer_id, content_id, bytes)?)
    });
    if result.is_err() {
        discard(&path);
    }
    result
}

fn discard(path: &Path) {
    for result in [
        fs::remove_dir_all(path.with_extension("cache")),
        fs::remove_file(path),
    ] {
        if let Err(error) = result
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "outbox cleanup incomplete");
        }
    }
}

fn prefix_directory(runtime: &AgentRuntime) -> PathBuf {
    runtime
        .config
        .state_directory
        .join(TRANSFER_STATE)
        .join("sender-delivery")
}

fn remove_prefix(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "sender prefix cleanup failed");
    }
}

pub(super) fn release(runtime: &AgentRuntime, transfer: &Transfer) {
    if let Some(path) = job_path(runtime, transfer) {
        if let Some(name) = path.file_name() {
            remove_prefix(&prefix_directory(runtime).join(name).with_extension("b3"));
        }
        discard(&path);
    }
}

pub(super) fn finished(transfer: &Transfer) -> bool {
    transfer.state.is_terminal()
        && !transfer
            .failure
            .as_ref()
            .is_some_and(TransferFailure::is_recoverable)
}

// The sealed record is written once at enqueue. Retries never extend its lifetime.
pub(super) fn expire(runtime: &AgentRuntime, transfer: &Transfer, now: SystemTime) -> Result<bool> {
    let Some(path) = job_path(runtime, transfer) else {
        return Ok(false);
    };
    // Only a missing sealed record permits a fallback. Don't expire jobs
    // on a transient I/O error or while the entire directory is unavailable.
    let metadata = match fs::metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::metadata(path.with_extension("cache"))
        }
        result => result,
    };
    let expired = match metadata {
        Ok(record) => record
            .modified()
            .ok()
            .and_then(|time| now.duration_since(time).ok())
            .is_some_and(|age| age >= RETENTION),
        Err(error) => {
            error.kind() == io::ErrorKind::NotFound && fs::read_dir(jobs(runtime)).is_ok()
        }
    };
    if !expired {
        return Ok(false);
    }
    {
        let active = lock(&runtime.active_outgoing)?;
        if active.contains_key(transfer.id.as_str()) {
            return Ok(false);
        }
        let mut store = lock(&runtime.store)?;
        if store.transfer(transfer.id.as_str())?.as_ref() != Some(transfer) {
            return Ok(false);
        }
        if transfer.state.can_cancel() {
            store.cancel_transfer(&transfer.id)?;
        } else if transfer.state == TransferState::Failed {
            store.remove_transfer(&transfer.id)?;
        } else if transfer.state == TransferState::AwaitingDeliveryProof {
            store.fail_outgoing_transfer(
                &transfer.id,
                TransferFailure {
                    code: FailureCode::ReceiverFinalizationOutcomeUnknown,
                    phase: FailurePhase::Committing,
                    retryable: false,
                    recovery_action: RecoveryAction::None,
                },
            )?;
        } else {
            return Ok(false);
        }
    }
    release(runtime, transfer);
    record_agent_event(
        runtime,
        AgentEvent::TransferChanged {
            transfer_id: transfer.id.to_string(),
        },
    )?;
    tracing::info!(transfer_id = %transfer.id, "offline send expired");
    Ok(true)
}

pub(super) fn sweep(runtime: &AgentRuntime, now: SystemTime, startup: bool) -> Result<()> {
    let transfers = lock(&runtime.store)?.transfers();
    let mut keep = HashSet::new();
    for transfer in transfers {
        if transfer.direction != TransferDirection::Send || finished(&transfer) {
            continue;
        }
        if !expire(runtime, &transfer, now)?
            && startup
            && let Some(path) = job_path(runtime, &transfer)
        {
            keep.insert(path);
        }
    }
    // Only before accepting requests: an unregistered job may otherwise be mid-copy.
    if startup && let Ok(entries) = fs::read_dir(prefix_directory(runtime)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if api::TransferJobStore::has_job_stem(&path)
                && path.extension().is_some_and(|ext| ext == "b3")
                && !keep.contains(&jobs(runtime).join(entry.file_name()).with_extension("json"))
            {
                remove_prefix(&path);
            }
        }
    }
    if startup && jobs(runtime).try_exists()? {
        for entry in fs::read_dir(jobs(runtime))? {
            let path = entry?.path();
            if let Some(name) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix('.'))
                && name.ends_with(".tmp")
                && api::TransferJobStore::has_job_stem(Path::new(name))
            {
                if let Err(error) = fs::remove_file(&path) {
                    tracing::warn!(%error, "temporary outbox cleanup failed");
                }
                continue;
            }
            if api::TransferJobStore::has_job_stem(&path)
                && path
                    .extension()
                    .is_some_and(|ext| ext == "cache" || ext == "json")
                && !keep.contains(&path.with_extension("json"))
            {
                discard(&path.with_extension("json"));
            }
        }
    }
    Ok(())
}

pub(super) fn start(runtime: &Arc<AgentRuntime>) -> Result<()> {
    sweep(runtime, SystemTime::now(), true)?;
    let weak = Arc::downgrade(runtime);
    let shutdown = runtime.shutdown.clone();
    spawn_background_task(runtime, async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
            }
            let Some(runtime) = weak.upgrade() else {
                return;
            };
            if let Err(error) = sweep(&runtime, SystemTime::now(), false) {
                tracing::warn!(%error, "outbox sweep failed");
            }
        }
    })
}
