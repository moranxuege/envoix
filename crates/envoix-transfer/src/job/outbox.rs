//! A queued send either owns every regular file or retains all references.
//! The caller publishes the queue entry only after the sealed job is durable.

use std::io;
use std::path::Path;

use tokio::fs;

use super::{
    CanonicalTransferJob, JobLifecycle, LocalSourceOrigin, ManifestEntryKindV2, TransferJobError,
    TransferJobStore,
};

const MAX_TASK_BYTES: u64 = 100 * 1024 * 1024;
const CACHE_BYTES: u64 = 1024 * 1024 * 1024;

// The application owns its store exclusively. Serialize snapshot admission
// with cancellation in this process, never the lifetime of a transfer.
static ADMISSION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl TransferJobStore {
    /// Seal and save a new offline send. The flag means no original file grants
    /// are needed. Already staged provider files are never copied again.
    pub async fn seal_for_outbox(
        &self,
        job: CanonicalTransferJob,
    ) -> Result<(CanonicalTransferJob, bool), TransferJobError> {
        self.seal_with_budget(job, CACHE_BYTES).await
    }

    /// Work from the durable draft, so a stale handle cannot recreate a
    /// deleted send. Only replace the caller's job after a successful save.
    pub async fn seal_saved_for_outbox(
        &self,
        job: &mut CanonicalTransferJob,
    ) -> Result<bool, TransferJobError> {
        let _admission = ADMISSION.lock().await;
        let current = self.current_record(job).await?;
        if current.lifecycle == JobLifecycle::Sealed {
            return self.uses_snapshot(&current).await;
        }
        let (sealed, cached) = self.persist_outbox(current, CACHE_BYTES).await?;
        *job = sealed;
        Ok(cached)
    }

    async fn seal_with_budget(
        &self,
        job: CanonicalTransferJob,
        budget: u64,
    ) -> Result<(CanonicalTransferJob, bool), TransferJobError> {
        let _admission = ADMISSION.lock().await;
        if fs::try_exists(self.job_path(job.job_id)).await? {
            return Err(TransferJobError::InvalidRecord(
                "outbox job already exists".into(),
            ));
        }
        self.persist_outbox(job, budget).await
    }

    async fn persist_outbox(
        &self,
        mut job: CanonicalTransferJob,
        budget: u64,
    ) -> Result<(CanonicalTransferJob, bool), TransferJobError> {
        let cache = self.job_path(job.job_id).with_extension("cache");
        let summary = job.inventory_summary();
        let eligible = job.lifecycle == JobLifecycle::ReadyToSend
            && summary.file_count != 0
            && summary.total_plaintext_bytes <= MAX_TASK_BYTES.min(budget)
            && job.selections.iter().all(|selection| {
                selection.origin == LocalSourceOrigin::Filesystem && !selection.job_owned_staging
            });

        let mut cached = false;
        if eligible {
            // Never adopt or replace partial output from another operation.
            if fs::try_exists(&cache).await? {
                return Err(TransferJobError::InvalidRecord(
                    "outbox snapshot already exists for a mutable job".into(),
                ));
            }
            let available = budget - summary.total_plaintext_bytes;
            match self.try_snapshot(&mut job, &cache, available).await {
                Ok(copied) => cached = copied,
                Err(error) => {
                    tracing::warn!(%error, "outbox snapshot unavailable, retaining file references");
                }
            }
        }
        let save = async {
            job.seal_for_send()?;
            self.save(&job).await
        }
        .await;
        if let Err(error) = save {
            if cached {
                discard_snapshot(&cache).await;
            }
            return Err(error);
        }
        Ok((job, cached))
    }

    async fn try_snapshot(
        &self,
        job: &mut CanonicalTransferJob,
        cache: &Path,
        available: u64,
    ) -> Result<bool, TransferJobError> {
        fs::create_dir_all(&self.directory).await?;
        let root = self.directory.clone();
        let fits = tokio::task::spawn_blocking(move || fits_budget(&root, available))
            .await
            .map_err(io::Error::other)??;
        if !fits {
            return Ok(false);
        }
        #[cfg(unix)]
        fs::DirBuilder::new().mode(0o700).create(cache).await?;
        #[cfg(not(unix))]
        fs::create_dir(cache).await?;
        if let Err(error) = job.snapshot_files(cache).await {
            discard_snapshot(cache).await;
            return Err(error);
        }
        Ok(true)
    }

    /// Commit cancellation before removing any owned bytes. A stale picker
    /// handle must not cancel a send which has since moved into the queue.
    pub async fn cancel_saved_job(
        &self,
        job: &mut CanonicalTransferJob,
    ) -> Result<(), TransferJobError> {
        if job.lifecycle == JobLifecycle::Canceled {
            return Ok(());
        }
        let _admission = ADMISSION.lock().await;
        let mut draft = self.current_record(job).await?;
        draft.cancel()?;
        self.save(&draft).await?;
        *job = draft;

        if job.sealed.is_some() {
            match self.uses_snapshot(job).await {
                Ok(true) => {
                    discard_snapshot(&self.job_path(job.job_id).with_extension("cache")).await
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(%error, "outbox cache cleanup deferred"),
            }
        }
        Ok(())
    }

    async fn current_record(
        &self,
        opened: &CanonicalTransferJob,
    ) -> Result<CanonicalTransferJob, TransferJobError> {
        let current = self.load(opened.job_id).await?.ok_or_else(|| {
            TransferJobError::InvalidRecord("transfer job is no longer present".into())
        })?;
        if current.job_id != opened.job_id
            || current.lifecycle != opened.lifecycle
            || current.selection_revision != opened.selection_revision
            || current.structural_digest() != opened.structural_digest()
        {
            return Err(TransferJobError::InvalidRecord(
                "transfer selection changed since it was opened".into(),
            ));
        }
        Ok(current)
    }

    /// Matches the stem shared by job records, snapshots and resume data.
    pub fn has_job_stem(path: &Path) -> bool {
        path.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("job-"))
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    async fn uses_snapshot(&self, job: &CanonicalTransferJob) -> Result<bool, TransferJobError> {
        // Source bindings were fingerprinted under a canonical path. Job
        // directories may be reached through a platform alias such as /var.
        let root = fs::canonicalize(&self.directory).await?;
        let cache = Self::new(root).job_path(job.job_id).with_extension("cache");
        let mut found = false;
        for item in &job.inventory {
            if item.kind == ManifestEntryKindV2::RegularFile {
                let binding = job
                    .source_bindings
                    .get(&item.item_id)
                    .ok_or(TransferJobError::UnknownItem(item.item_id))?;
                if binding.path != cache.join(item.item_id.0.to_string()) {
                    return Ok(false);
                }
                found = true;
            }
        }
        if found
            && job.lifecycle == JobLifecycle::Sealed
            && !fs::symlink_metadata(&cache).await?.is_dir()
        {
            return Err(TransferJobError::SourceChanged);
        }
        Ok(found)
    }
}

fn fits_budget(root: &Path, mut available: u64) -> io::Result<bool> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if !TransferJobStore::has_job_stem(&path)
            || path.extension().is_none_or(|ext| ext != "cache")
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        for file in std::fs::read_dir(path)? {
            let file = file?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.len() > available {
                return Ok(false);
            }
            available -= metadata.len();
        }
    }
    Ok(true)
}

async fn discard_snapshot(cache: &Path) {
    if let Err(error) = fs::remove_dir_all(cache).await
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(kind = ?error.kind(), "outbox cache cleanup deferred");
    }
}

#[cfg(test)]
mod tests;
