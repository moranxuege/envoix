//! A BLAKE3 forest of complete 4 MiB plaintext subtrees in file order.
//! The final subtree (even a full one) participates in the root operation.
use blake3::hazmat::{
    ChainingValue, HasherExt, Mode, merge_subtrees_non_root, merge_subtrees_root,
};
use envoix_protocol::manifest_v2::DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES;

pub(crate) const BLOCK: u64 = DEFAULT_MANIFEST_V2_BLOCK_PLAINTEXT_BYTES as u64;
const _: () = assert!(BLOCK.is_power_of_two() && BLOCK >= blake3::CHUNK_LEN as u64);

pub(crate) fn subtree(offset: u64, bytes: &[u8]) -> ChainingValue {
    debug_assert!(offset.is_multiple_of(BLOCK));
    debug_assert!(!bytes.is_empty() && bytes.len() as u64 <= BLOCK);
    blake3::Hasher::new()
        .set_input_offset(offset)
        .update(bytes)
        .finalize_non_root()
}

#[derive(Default)]
pub(crate) struct BlockTree {
    blocks: u64,
    stack: Vec<ChainingValue>,
}

impl BlockTree {
    pub(crate) fn blocks(&self) -> u64 {
        self.blocks
    }

    // One left subtree per set bit in the number of complete blocks.
    pub(crate) fn merge(&mut self, mut cv: ChainingValue) {
        for _ in 0..self.blocks.trailing_ones() {
            let left = self.stack.pop().expect("one subtree per occupied level");
            cv = merge_subtrees_non_root(&left, &cv, Mode::Hash);
        }
        self.stack.push(cv);
        self.blocks += 1;
    }

    pub(crate) fn finish(&self, mut right: ChainingValue) -> blake3::Hash {
        let (left, rest) = self.stack.split_first().expect("non-empty left subtree");
        for cv in rest.iter().rev() {
            right = merge_subtrees_non_root(cv, &right, Mode::Hash);
        }
        merge_subtrees_root(left, &right, Mode::Hash)
    }
}
