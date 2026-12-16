//! Sender-only acceleration. The receiver's authenticated block boundary
//! remains authoritative. Each full non-final block is a BLAKE3 subtree.
use blake3::hazmat::{
    ChainingValue, HasherExt, Mode, merge_subtrees_non_root, merge_subtrees_root,
};
use envoix_protocol::manifest_v2::{ContentDigestV2, DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES};
use std::io::{self, SeekFrom};
use std::path::Path;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};

const BLOCK: u64 = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64;
const RECORD: usize = 2 * blake3::OUT_LEN;
const _: () = assert!(BLOCK.is_power_of_two() && BLOCK >= blake3::CHUNK_LEN as u64);

pub(super) struct Prefix {
    blocks: u64,
    stack: Vec<ChainingValue>,
    journal: Option<fs::File>,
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
            blocks: 0,
            stack: Vec::new(),
            journal: None,
            key: [0; 32],
        }
    }

    pub(super) async fn restore(path: &Path, key: [u8; 32], confirmed: u64) -> Self {
        let mut prefix = Self {
            key,
            ..Self::empty()
        };
        match prefix.replay(path, confirmed).await {
            Ok(file) => prefix.journal = Some(file),
            Err(error) => tracing::debug!(%error, "sender prefix cache unavailable"),
        }
        prefix
    }

    async fn replay(&mut self, path: &Path, confirmed: u64) -> io::Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        options
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        #[cfg(windows)]
        if fs::symlink_metadata(path).await.is_ok_and(|m| !m.is_file()) {
            return Err(io::Error::other("invalid sender cache path"));
        }
        let file = options.open(path).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata().await?;
            if !metadata.is_file() || metadata.nlink() != 1 {
                return Err(io::Error::other("invalid sender cache file"));
            }
        }
        let mut reader = BufReader::new(file);
        let mut record = [0; RECORD];
        while self.blocks < confirmed {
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
            self.merge(cv);
        }
        let mut file = reader.into_inner();
        let end = self.blocks * RECORD as u64;
        file.set_len(end).await?;
        file.seek(SeekFrom::Start(end)).await?;
        Ok(file)
    }

    fn record(&self, cv: ChainingValue) -> [u8; RECORD] {
        let mut hash = blake3::Hasher::new_keyed(&self.key);
        hash.update(&self.blocks.to_le_bytes()).update(&cv);
        let mut record = [0; RECORD];
        record[..blake3::OUT_LEN].copy_from_slice(&cv);
        record[blake3::OUT_LEN..].copy_from_slice(hash.finalize().as_bytes());
        record
    }

    pub(super) fn offset(&self) -> u64 {
        self.blocks * BLOCK
    }

    fn subtree(&self, bytes: &[u8]) -> ChainingValue {
        blake3::Hasher::new()
            .set_input_offset(self.offset())
            .update(bytes)
            .finalize_non_root()
    }

    pub(super) async fn push(&mut self, bytes: &[u8]) {
        debug_assert_eq!(bytes.len() as u64, BLOCK);
        let cv = self.subtree(bytes);
        let record = self.record(cv);
        if let Some(file) = &mut self.journal
            && let Err(error) = write_record(file, &record).await
        {
            tracing::debug!(%error, "sender prefix cache write failed");
            self.journal = None;
        }
        self.merge(cv);
    }

    // One left subtree per set bit in the number of complete blocks.
    fn merge(&mut self, mut cv: ChainingValue) {
        for _ in 0..self.blocks.trailing_ones() {
            let left = self.stack.pop().expect("one subtree per occupied level");
            cv = merge_subtrees_non_root(&left, &cv, Mode::Hash);
        }
        self.stack.push(cv);
        self.blocks += 1;
    }

    pub(super) fn finish(&self, last: &[u8]) -> blake3::Hash {
        let Some((left, rest)) = self.stack.split_first() else {
            return blake3::hash(last);
        };
        let mut right = self.subtree(last);
        for cv in rest.iter().rev() {
            right = merge_subtrees_non_root(cv, &right, Mode::Hash);
        }
        merge_subtrees_root(left, &right, Mode::Hash)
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
        let mut tree = Prefix::restore(&path, key, 0).await;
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
            tree = Prefix::restore(&path, key, u64::from(index) + 1).await;
            assert_eq!(tree.offset(), (u64::from(index) + 1) * BLOCK);
            for tail in [1, 1023, 1024, 1025, 8193] {
                let mut expected = reference.clone();
                expected.update(&block[..tail]);
                assert_eq!(tree.finish(&block[..tail]), expected.finalize());
            }
        }
    }

    #[tokio::test]
    async fn stale_corrupt_and_unconfirmed_records_cannot_advance_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress");
        let key = [3; 32];
        let block = vec![7; BLOCK as usize];
        let mut tree = Prefix::restore(&path, key, 0).await;
        for _ in 0..4 {
            tree.push(&block).await;
        }
        drop(tree);
        let mut records = fs::read(&path).await.unwrap();
        assert_eq!(records.len(), 4 * RECORD);
        assert_eq!(Prefix::restore(&path, key, 2).await.offset(), 2 * BLOCK);
        records[RECORD] ^= 1;
        fs::write(&path, &records).await.unwrap();
        assert_eq!(Prefix::restore(&path, key, 4).await.offset(), BLOCK);
        fs::write(&path, &records[..RECORD + 5]).await.unwrap();
        assert_eq!(Prefix::restore(&path, key, 4).await.offset(), BLOCK);
        assert_eq!(Prefix::restore(&path, [4; 32], 4).await.offset(), 0);
        assert_eq!(Prefix::restore(dir.path(), key, 4).await.offset(), 0);
    }
}
