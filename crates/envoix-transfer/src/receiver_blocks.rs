//! Receiver-owned index of 4 MiB BLAKE3 subtrees. No peer-supplied hashes.
use super::{ContentDigestV2, DestinationPlanErrorV2, ManifestV2DataError, fs};
use crate::ReceiverBlockCheckpointV2;
use crate::block_tree::{BLOCK, BlockTree, subtree};
use blake3::hazmat::ChainingValue;
use envoix_protocol::manifest_v2_frames::RepairBitmapV2;
use std::collections::VecDeque;
use std::fs::Metadata;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

// Bound per-file index memory to 32 MiB. Larger files and other block
// geometries still use the streaming verifier and contiguous resume.
const MAX_INDEXED_BLOCKS: u64 = 1 << 20;

pub(super) fn supported(size: u64, block_bytes: u64) -> bool {
    block_bytes == BLOCK && size > BLOCK && size.div_ceil(BLOCK) <= MAX_INDEXED_BLOCKS
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct Revision {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    object: (u64, u64, i64, i64),
}

impl Revision {
    pub(super) fn of(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            object: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        }
    }

    pub(super) fn check(&self, metadata: &Metadata) -> Result<(), ManifestV2DataError> {
        if *self != Self::of(metadata) {
            return Err(DestinationPlanErrorV2::InvalidEntryState.into());
        }
        Ok(())
    }

    // This is a local stale-cache detector. Only trust durable stamps where
    // both identity and a high-resolution change time are available.
    #[cfg(unix)]
    pub(super) fn stamp(
        &self,
        manifest: ContentDigestV2,
        entry: u32,
        prefix: ChainingValue,
    ) -> Option<ContentDigestV2> {
        let (dev, ino, ctime, nanos) = self.object;
        let modified = self.modified?.duration_since(std::time::UNIX_EPOCH).ok()?;
        if ino == 0 || nanos == 0 || modified.subsec_nanos() == 0 {
            return None;
        }
        let mut hash = blake3::Hasher::new_derive_key("envoix/manifest/v2/staging-revision/v1");
        hash.update(&manifest.0)
            .update(&entry.to_le_bytes())
            .update(&dev.to_le_bytes())
            .update(&ino.to_le_bytes())
            .update(&self.len.to_le_bytes())
            .update(&modified.as_nanos().to_le_bytes())
            .update(&ctime.to_le_bytes())
            .update(&nanos.to_le_bytes())
            .update(&prefix);
        Some(ContentDigestV2(*hash.finalize().as_bytes()))
    }

    #[cfg(not(unix))]
    pub(super) fn stamp(
        &self,
        _: ContentDigestV2,
        _: u32,
        _: ChainingValue,
    ) -> Option<ContentDigestV2> {
        None
    }
}

pub(super) struct VerifiedBlocks {
    tree: BlockTree,
    // Only populated for verified blocks beyond a gap on this connection.
    suffix: VecDeque<(u64, ChainingValue)>,
    prefix: ChainingValue,
    pub(super) last: Option<ReceiverBlockCheckpointV2>,
    pub(super) revision: Revision,
}

impl VerifiedBlocks {
    pub(super) fn new(metadata: &Metadata) -> Self {
        Self {
            tree: BlockTree::default(),
            suffix: VecDeque::new(),
            prefix: [0; blake3::OUT_LEN],
            last: None,
            revision: Revision::of(metadata),
        }
    }

    pub(super) fn len(&self) -> u64 {
        self.tree.blocks()
    }

    pub(super) fn repair_bitmap(&self, entry_id: u32) -> Option<RepairBitmapV2> {
        let &(last, _) = self.suffix.back()?;
        let first_block = self.len();
        let mut verified = vec![0; ((last - first_block) / 8 + 1) as usize];
        for &(index, _) in &self.suffix {
            let bit = index - first_block;
            verified[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        Some(RepairBitmapV2 {
            entry_id,
            first_block,
            verified,
        })
    }

    pub(super) fn has_suffix(&self) -> bool {
        !self.suffix.is_empty()
    }

    fn push(&mut self, cv: ChainingValue) {
        // For one subtree the CV is only a stamp input. A single-block file
        // always uses the streaming hasher to obtain a real BLAKE3 root.
        self.prefix = if self.len() == 0 {
            cv
        } else {
            *self.tree.finish(cv).as_bytes()
        };
        self.tree.merge(cv);
    }

    pub(super) fn digest(&self) -> Option<ContentDigestV2> {
        (self.len() > 1).then_some(ContentDigestV2(self.prefix))
    }

    pub(super) fn written(
        &mut self,
        bytes: &[u8],
        metadata: &Metadata,
        manifest: ContentDigestV2,
        entry: u32,
    ) {
        let index = self.len();
        let cv = subtree(index * BLOCK, bytes);
        self.push(cv);
        while let Some(&(next, verified)) = self.suffix.front() {
            if next != self.len() {
                break;
            }
            self.suffix.pop_front();
            self.push(verified);
        }
        self.revision = Revision::of(metadata);
        self.last = Some(ReceiverBlockCheckpointV2 {
            index,
            cv,
            stamp: self.revision.stamp(manifest, entry, self.prefix),
        });
    }

    pub(super) async fn recover(
        file: &mut fs::File,
        hashes: &[ChainingValue],
        committed: u64,
        repair_budget: usize,
        stamp: Option<ContentDigestV2>,
        manifest: ContentDigestV2,
        entry: u32,
    ) -> Result<Self, ManifestV2DataError> {
        let metadata = file.metadata().await?;
        if hashes.is_empty() || metadata.len().div_ceil(BLOCK) != hashes.len() as u64 {
            return Err(DestinationPlanErrorV2::InvalidEntryState.into());
        }
        let mut verified = Self::new(&metadata);
        if let Some(stamp) = stamp
            && committed == hashes.len() as u64
        {
            let (&last, earlier) = hashes.split_last().expect("non-empty block index");
            for &cv in earlier {
                verified.tree.merge(cv);
            }
            verified.push(last);
            if verified.revision.stamp(manifest, entry, verified.prefix) == Some(stamp) {
                return Ok(verified);
            }
            verified = Self::new(&metadata);
        }
        file.rewind().await?;
        let mut buffer = vec![0; BLOCK as usize];
        for (index, &expected) in hashes.iter().enumerate() {
            let index = index as u64;
            if index > verified.len() && (index - verified.len()) / 8 >= repair_budget as u64 {
                break;
            }
            let offset = index * BLOCK;
            let len = (metadata.len() - offset).min(BLOCK) as usize;
            file.read_exact(&mut buffer[..len]).await?;
            let actual = subtree(offset, &buffer[..len]);
            // Never advance past a write that did not reach its journal line.
            if actual == expected && index != committed {
                if index == verified.len() {
                    verified.push(actual);
                } else {
                    verified.suffix.push_back((index, actual));
                }
            }
        }
        verified.revision.check(&file.metadata().await?)?;
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unchanged_stamps_avoid_reads_and_stale_stamps_fall_back_to_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("staged");
        let manifest = ContentDigestV2([23; 32]);
        let bytes = vec![17; BLOCK as usize * 2 + 13];
        fs::write(&path, &bytes).await.unwrap();
        let mut file = fs::File::open(&path).await.unwrap();
        let metadata = file.metadata().await.unwrap();
        let mut state = VerifiedBlocks::new(&metadata);
        let mut hashes = Vec::new();
        for chunk in bytes.chunks(BLOCK as usize) {
            state.written(chunk, &metadata, manifest, 0);
            hashes.push(state.last.unwrap().cv);
        }
        let digest = Some(ContentDigestV2(*blake3::hash(&bytes).as_bytes()));
        assert_eq!(state.digest(), digest);
        let stamp = state.last.unwrap().stamp;
        let restored = VerifiedBlocks::recover(
            &mut file,
            &hashes,
            hashes.len() as u64,
            0,
            stamp,
            manifest,
            0,
        )
        .await
        .unwrap();
        assert_eq!(restored.digest(), digest);
        assert_eq!(
            file.stream_position().await.unwrap(),
            if stamp.is_some() { 0 } else { metadata.len() }
        );
        // Changing the binding invalidates the stamp, even with identical data.
        let restored = VerifiedBlocks::recover(
            &mut file,
            &hashes,
            hashes.len() as u64,
            0,
            stamp,
            manifest,
            1,
        )
        .await
        .unwrap();
        assert_eq!(restored.digest(), digest);
        assert_eq!(file.stream_position().await.unwrap(), metadata.len());
        hashes[1][0] ^= 1;
        let restored = VerifiedBlocks::recover(
            &mut file,
            &hashes,
            hashes.len() as u64,
            0,
            stamp,
            manifest,
            0,
        )
        .await
        .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored.digest(), None);
    }

    #[test]
    fn indexing_requires_the_default_geometry_and_bounded_storage() {
        assert!(!supported(BLOCK, BLOCK));
        assert!(supported(BLOCK + 1, BLOCK));
        assert!(!supported(BLOCK + 1, BLOCK / 2));
        assert!(supported(BLOCK * MAX_INDEXED_BLOCKS, BLOCK));
        assert!(!supported(BLOCK * MAX_INDEXED_BLOCKS + 1, BLOCK));
        assert!(!supported(u64::MAX, BLOCK));
    }
}
