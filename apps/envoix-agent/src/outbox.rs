use super::*;

pub(super) const TRANSFER_STATE: &str = "outbox/transfer-state-v2";
const MAX_TASK_BYTES: u64 = 100 * 1024 * 1024;
const CACHE_BYTES: u64 = 1024 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

// The engine store already excludes other processes. Serialize only snapshot
// admissions, never network work or product state operations.
static ADMISSION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

fn managed(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("job-"))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn used_bytes(root: &Path) -> io::Result<u64> {
    let mut used = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if managed(&path)
            && path.extension().is_some_and(|ext| ext == "cache")
            && entry.file_type()?.is_dir()
        {
            for file in fs::read_dir(path)? {
                used = used.saturating_add(file?.metadata()?.len());
            }
        }
    }
    Ok(used)
}

async fn snapshot(
    job: &mut api::CanonicalTransferJob,
    path: &Path,
    bytes: u64,
    limit: u64,
) -> Result<()> {
    if bytes > MAX_TASK_BYTES || bytes > limit {
        return Ok(());
    }
    let _guard = ADMISSION.lock().await;
    let root = path
        .parent()
        .context("missing outbox directory")?
        .to_owned();
    tokio::fs::create_dir_all(&root).await?;
    let used = tokio::task::spawn_blocking(move || used_bytes(&root)).await??;
    if used > limit - bytes {
        return Ok(());
    }
    let directory = path.with_extension("cache");
    tokio::fs::create_dir(&directory).await?;
    if let Err(error) = job.snapshot_files(&directory).await {
        tokio::fs::remove_dir_all(directory).await?;
        return Err(error.into());
    }
    Ok(())
}

pub(super) async fn enqueue(
    runtime: &AgentRuntime,
    device: &str,
    mut job: api::CanonicalTransferJob,
) -> Result<Transfer> {
    let (content_id, transfer_id) = agent_transfer_ids(&job)?;
    let bytes = job.inventory_summary().total_plaintext_bytes;
    let store = api::TransferJobStore::new(jobs(runtime));
    let path = store.job_path(job.job_id());
    if let Err(error) = snapshot(&mut job, &path, bytes, CACHE_BYTES).await {
        tracing::warn!(%transfer_id, %error, "snapshot unavailable, retaining original source references");
    }
    let result = async {
        job.seal_for_send()?;
        store.save(&job).await?;
        Ok(lock(&runtime.store)?.create_transfer(device, transfer_id, content_id, bytes)?)
    }
    .await;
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
    let expired = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|time| now.duration_since(time).ok())
        .is_some_and(|age| age >= RETENTION);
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
            if managed(&path)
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
                && managed(Path::new(name))
            {
                if let Err(error) = fs::remove_file(&path) {
                    tracing::warn!(%error, "temporary outbox cleanup failed");
                }
                continue;
            }
            if managed(&path)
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn prepared(paths: &[&Path]) -> api::CanonicalTransferJob {
        let mut job = api::CanonicalTransferJob::new(api::CompressionPolicyV2::Smart).unwrap();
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
        let jobs = api::TransferJobStore::new(&root);
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, b"abc").unwrap();
        fs::write(&b, b"def").unwrap();
        let mut first = prepared(&[&a, &b]).await;
        let mut second = prepared(&[&a, &b]).await;
        let one = jobs.job_path(first.job_id());
        let two = jobs.job_path(second.job_id());
        let (x, y) = tokio::join!(
            snapshot(&mut first, &one, 6, 9),
            snapshot(&mut second, &two, 6, 9)
        );
        x.unwrap();
        y.unwrap();
        assert_eq!(used_bytes(&root).unwrap(), 6);
        fs::remove_file(a).unwrap();
        fs::remove_file(b).unwrap();
        assert_ne!(
            one.with_extension("cache").exists(),
            two.with_extension("cache").exists()
        );
        for (mut job, path) in [(first, one), (second, two)] {
            let cached = path.with_extension("cache").exists();
            let manifest = job.seal_for_send().unwrap();
            assert!(manifest.entries.iter().all(|entry| matches!(
                entry.content_digest,
                api::EntryContentDigestV2::Known(_)
            ) == cached));
            for id in 0..2 {
                assert_eq!(
                    job.source_for_sealed_entry(id)
                        .unwrap()
                        .open()
                        .await
                        .is_ok(),
                    path.with_extension("cache").exists()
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
        let mut job = prepared(&[&a, &b]).await;
        let bytes = job.inventory_summary().total_plaintext_bytes;
        assert_eq!(bytes, MAX_TASK_BYTES + 1);
        let path = api::TransferJobStore::new(dir.path()).job_path(job.job_id());
        snapshot(&mut job, &path, bytes, CACHE_BYTES).await.unwrap();
        assert!(!path.with_extension("cache").exists());
        discard(&path);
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
        let mut job = prepared(&[&a, &b]).await;
        let path = api::TransferJobStore::new(dir.path()).job_path(job.job_id());
        fs::write(&b, b"changed").unwrap();
        assert!(snapshot(&mut job, &path, 2, CACHE_BYTES).await.is_err());
        assert!(!path.with_extension("cache").exists());
        let manifest = job.seal_for_send().unwrap();
        assert!(
            manifest
                .entries
                .iter()
                .all(|entry| entry.content_digest == api::EntryContentDigestV2::Deferred)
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
}
