//! Sender-only acceleration. The receiver's authenticated block boundary
//! remains authoritative. Each full non-final block is a BLAKE3 subtree.
use crate::block_tree::{BLOCK, BlockTree, subtree};
use blake3::hazmat::ChainingValue;
use envoix_protocol::manifest_v2::ContentDigestV2;
use envoix_protocol::manifest_v2_frames::RepairBitmapV2;
use std::io::{self, SeekFrom};
use std::path::Path;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};

const RECORD: usize = 2 * blake3::OUT_LEN;

pub(super) struct Prefix {
    tree: BlockTree,
    journal: Option<fs::File>,
    cached_through: u64,
    key: [u8; 32],
}

// Accept commits the manifest, generation and peer nonce. File metadata
// additionally invalidates local state when the source has been replaced.
pub(super) fn source_key(
    accept: ContentDigestV2,
    entry: u32,
    metadata: &std::fs::Metadata,
) -> Option<[u8; 32]> {
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let mut hash = blake3::Hasher::new_derive_key("envoix/manifest/v2/sender-prefix/v1");
    hash.update(&accept.0)
        .update(&entry.to_le_bytes())
        .update(&BLOCK.to_le_bytes())
        .update(&metadata.len().to_le_bytes())
        .update(&modified.as_nanos().to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hash.update(&metadata.dev().to_le_bytes())
            .update(&metadata.ino().to_le_bytes())
            .update(&metadata.ctime().to_le_bytes())
            .update(&metadata.ctime_nsec().to_le_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        hash.update(&metadata.creation_time().to_le_bytes());
    }
    Some(*hash.finalize().as_bytes())
}

// Complete Tokio's pending write before a retry can reuse the file.
// No fsync is required: lost records only cost a local rehash.
async fn write_record(file: &mut fs::File, record: &[u8; RECORD]) -> io::Result<()> {
    file.write_all(record).await?;
    file.flush().await
}

impl Prefix {
    pub(super) fn empty() -> Self {
        Self {
            tree: BlockTree::default(),
            journal: None,
            cached_through: 0,
            key: [0; 32],
        }
    }

    pub(super) async fn restore(
        path: &Path,
        key: [u8; 32],
        confirmed: u64,
        repair_end: u64,
    ) -> Self {
        let mut prefix = Self {
            key,
            ..Self::empty()
        };
        match prefix.replay(path, confirmed, repair_end).await {
            Ok(file) => prefix.journal = Some(file),
            Err(error) => tracing::debug!(%error, "sender prefix cache unavailable"),
        }
        prefix
    }

    async fn replay(
        &mut self,
        path: &Path,
        confirmed: u64,
        repair_end: u64,
    ) -> io::Result<fs::File> {
        let (file, metadata) = crate::local_file::open_private(path, true).await?;
        let file = self.read_run(file, confirmed, None).await?;
        // Retain only records that can be used on this connection. They are
        // independently checked at their original offsets before each skip.
        self.cached_through = repair_end.min(metadata.len() / RECORD as u64);
        let records = self.tree.blocks().max(self.cached_through);
        file.set_len(records * RECORD as u64).await?;
        Ok(file)
    }

    async fn read_run(
        &mut self,
        file: fs::File,
        end: u64,
        repair: Option<&RepairBitmapV2>,
    ) -> io::Result<fs::File> {
        let mut reader = BufReader::new(file);
        let mut record = [0; RECORD];
        while self.tree.blocks() < end && repair.is_none_or(|map| map.contains(self.tree.blocks()))
        {
            match reader.read_exact(&mut record).await {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(error),
            }
            let mut cv = [0; blake3::OUT_LEN];
            cv.copy_from_slice(&record[..blake3::OUT_LEN]);
            if record != self.record(cv) {
                break;
            }
            self.tree.merge(cv);
        }
        let mut file = reader.into_inner();
        let end = self.tree.blocks() * RECORD as u64;
        // BufReader may have read past the first hole. The next real block
        // must replace the record at precisely that hole.
        file.seek(SeekFrom::Start(end)).await?;
        Ok(file)
    }

    /// Return a source seek offset only if a verified run was consumed.
    pub(super) async fn skip_verified(&mut self, map: &RepairBitmapV2) -> Option<u64> {
        let start = self.tree.blocks();
        if start >= self.cached_through || !map.contains(start) {
            return None;
        }
        let file = self.journal.take()?;
        match self.read_run(file, self.cached_through, Some(map)).await {
            Ok(file) => self.journal = Some(file),
            Err(error) => tracing::debug!(%error, "sender suffix cache unavailable"),
        }
        (self.tree.blocks() != start).then(|| self.offset())
    }

    fn record(&self, cv: ChainingValue) -> [u8; RECORD] {
        let mut hash = blake3::Hasher::new_keyed(&self.key);
        hash.update(&self.tree.blocks().to_le_bytes()).update(&cv);
        let mut record = [0; RECORD];
        record[..blake3::OUT_LEN].copy_from_slice(&cv);
        record[blake3::OUT_LEN..].copy_from_slice(hash.finalize().as_bytes());
        record
    }

    pub(super) fn offset(&self) -> u64 {
        self.tree.blocks() * BLOCK
    }

    pub(super) async fn push(&mut self, bytes: &[u8]) {
        debug_assert_eq!(bytes.len() as u64, BLOCK);
        let cv = subtree(self.offset(), bytes);
        let record = self.record(cv);
        if let Some(file) = &mut self.journal
            && let Err(error) = write_record(file, &record).await
        {
            tracing::debug!(%error, "sender prefix cache write failed");
            self.journal = None;
        }
        self.tree.merge(cv);
    }

    pub(super) fn finish(&self, last: &[u8]) -> blake3::Hash {
        if self.tree.blocks() == 0 {
            return blake3::hash(last);
        }
        self.tree.finish(subtree(self.offset(), last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resumed_tree_matches_blake3_for_irregular_and_exact_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress");
        let key = [42; 32];
        let mut tree = Prefix::restore(&path, key, 0, 0).await;
        let mut reference = blake3::Hasher::new();
        let mut block = vec![0; BLOCK as usize];
        assert_eq!(tree.finish(&[]), blake3::hash(&[]));
        for index in 0..9 {
            block.fill(index);
            let mut exact = reference.clone();
            exact.update(&block);
            assert_eq!(tree.finish(&block), exact.finalize());
            tree.push(&block).await;
            drop(tree);
            reference = exact;
            tree = Prefix::restore(&path, key, u64::from(index) + 1, 0).await;
            assert_eq!(tree.offset(), (u64::from(index) + 1) * BLOCK);
            for tail in [1, 1023, 1024, 1025, 8193] {
                let mut expected = reference.clone();
                expected.update(&block[..tail]);
                assert_eq!(tree.finish(&block[..tail]), expected.finalize());
            }
        }
    }

    #[tokio::test]
    async fn sparse_replay_stops_at_holes_and_repairs_one_bad_record_in_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefix.b3");
        let key = [97; 32];
        let mut tree = Prefix::restore(&path, key, 0, 0).await;
        let mut block = vec![0; BLOCK as usize];
        for index in 0..8 {
            block.fill(index);
            tree.push(&block).await;
        }
        drop(tree);
        let intact = fs::read(&path).await.unwrap();
        let mut altered = intact.clone();
        altered[3 * RECORD] ^= 1;
        fs::write(&path, altered).await.unwrap();
        let map = RepairBitmapV2 {
            entry_id: 0,
            first_block: 0,
            verified: vec![0b1101_1110],
        };
        let mut tree = Prefix::restore(&path, key, 0, 8).await;
        assert_eq!(tree.skip_verified(&map).await, None);
        for (index, expected) in [(0, 3), (3, 5), (5, 8)] {
            block.fill(index);
            tree.push(&block).await;
            assert_eq!(tree.skip_verified(&map).await, Some(expected * BLOCK));
        }
        assert_eq!(tree.skip_verified(&map).await, None);
        drop(tree);
        assert_eq!(fs::read(&path).await.unwrap(), intact);
        // A missing local suffix is not evidence that the receiver needs data.
        fs::write(&path, &intact[..RECORD * 2 + 3]).await.unwrap();
        let mut tree = Prefix::restore(&path, key, 0, 8).await;
        block.fill(0);
        tree.push(&block).await;
        assert_eq!(tree.skip_verified(&map).await, Some(2 * BLOCK));
        assert_eq!(tree.skip_verified(&map).await, None);
        assert_eq!(fs::metadata(&path).await.unwrap().len(), 2 * RECORD as u64);
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn linked_cache_is_discarded_without_touching_the_other_file() {
        let directory = tempfile::tempdir().unwrap();
        let other = directory.path().join("preserve-me");
        let path = directory.path().join("job.b3");
        fs::write(&other, b"unchanged").await.unwrap();
        fs::hard_link(&other, &path).await.unwrap();
        let state = Prefix::restore(&path, [4; 32], 0, 0).await;
        assert!(state.journal.is_none());
        assert_eq!(fs::read(&other).await.unwrap(), b"unchanged");
        #[cfg(unix)]
        {
            fs::remove_file(&path).await.unwrap();
            std::os::unix::fs::symlink(&other, &path).unwrap();
            let state = Prefix::restore(&path, [4; 32], 0, 0).await;
            assert!(state.journal.is_none());
            assert_eq!(fs::read(&other).await.unwrap(), b"unchanged");
        }
    }

    #[tokio::test]
    async fn stale_corrupt_and_unconfirmed_records_cannot_advance_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress");
        let key = [3; 32];
        let block = vec![7; BLOCK as usize];
        let mut tree = Prefix::restore(&path, key, 0, 0).await;
        for _ in 0..4 {
            tree.push(&block).await;
        }
        drop(tree);
        let mut records = fs::read(&path).await.unwrap();
        assert_eq!(records.len(), 4 * RECORD);
        assert_eq!(Prefix::restore(&path, key, 2, 0).await.offset(), 2 * BLOCK);
        records[RECORD] ^= 1;
        fs::write(&path, &records).await.unwrap();
        assert_eq!(Prefix::restore(&path, key, 4, 0).await.offset(), BLOCK);
        fs::write(&path, &records[..RECORD + 5]).await.unwrap();
        assert_eq!(Prefix::restore(&path, key, 4, 0).await.offset(), BLOCK);
        assert_eq!(Prefix::restore(&path, [4; 32], 4, 0).await.offset(), 0);
        assert_eq!(Prefix::restore(dir.path(), key, 4, 0).await.offset(), 0);
    }
}
