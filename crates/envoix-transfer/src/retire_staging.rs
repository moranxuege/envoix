//! Release private payloads only after the platform save and durable result
//! record both succeeded. Never walk or recursively delete a live directory.
use super::*;
use std::io::{self, ErrorKind};

impl LocalDestinationProviderV2 {
    pub(super) async fn retire_staging(&self, results: &[EntryResultV2]) {
        if results.len() != self.manifest.entries.len()
            || self
                .manifest
                .entries
                .iter()
                .zip(results)
                .any(|(entry, result)| {
                    result.identity.job_id != self.plan.job_id
                        || result.identity.generation != self.plan.generation
                        || result.entry_id != entry.entry_id
                        || result.final_size != entry.plaintext_size
                })
            || !self
                .save_ledger
                .roots
                .iter()
                .all(|root| matches!(root, RootSaveStateV2::Saved { .. }))
        {
            return;
        }
        let mut retained = 0;
        if self.plan.mode == DestinationModeV2::CopyAfterVerify {
            // The manifest is parent-first. Removing in reverse leaves extra
            // files alone and makes empty folders eligible after their children.
            for (entry, result) in self.manifest.entries.iter().zip(results).rev() {
                if result.result != EntryResultKindV2::Saved {
                    continue;
                }
                if retained_entry(self.retire_copy(entry, result).await) {
                    retained += 1;
                }
            }
            if retained_entry(remove_empty(&self.copy_publish_directory()).await) {
                retained += 1;
            }
        }
        if retained_entry(remove_empty(&self.plan.staging_directory).await) {
            retained += 1;
        }
        if retained != 0 {
            tracing::warn!(retained, "private receive staging retained after save");
        }
    }

    async fn retire_copy(&self, entry: &ManifestEntryV2, result: &EntryResultV2) -> io::Result<()> {
        let changed = || io::Error::other("staging identity changed");
        let path = &self.entry_paths[entry.entry_id as usize];
        if entry.kind == ManifestEntryKindV2::Directory {
            return remove_empty(path).await;
        }
        let parent = path.parent().ok_or_else(changed)?;
        if fs::canonicalize(parent).await? != parent {
            return Err(changed());
        }
        let digest = result.final_digest.ok_or_else(changed)?;
        let (mut file, metadata) = open_read_only(path, true).await?;
        if metadata.len() != entry.plaintext_size {
            return Err(changed());
        }
        let current = VerifiedFile::capture(&file, Revision::of(&metadata), digest)?;
        match self.private_copies.get(&entry.entry_id) {
            Some(expected) if *expected != current => return Err(changed()),
            Some(_) => {}
            // Recovery can reopen an already published root without having
            // seen its staging descriptor. Only that path needs a digest read.
            None if hash_open_file(&mut file, entry.plaintext_size).await? != Some(digest) => {
                return Err(changed());
            }
            None => {}
        }
        let live = fs::symlink_metadata(path).await?;
        if !live.is_file() || current.revision != Revision::of(&live) {
            return Err(changed());
        }
        fs::remove_file(path).await
    }
}

fn retained_entry(result: io::Result<()>) -> bool {
    result.is_err_and(|error| error.kind() != ErrorKind::NotFound)
}

async fn remove_empty(path: &Path) -> io::Result<()> {
    if fs::canonicalize(path).await? != path {
        return Err(io::Error::other("staging directory changed"));
    }
    fs::remove_dir(path).await
}
