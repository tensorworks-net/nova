use crate::{files::Hash, protocol::MAX_BLOCK};
use sha2::{Digest, Sha256};

pub(crate) const ALGORITHM: &str = "sha256-tree";
pub(crate) const LEAF: u64 = 16 * 1024;
const MAX_HEIGHT: u8 = (MAX_BLOCK / LEAF).ilog2() as u8;

pub(crate) fn valid(digest: &[u8], size: u64) -> bool {
    digest.len() == 33 && digest[0] <= MAX_HEIGHT && (1..=LEAF << digest[0]).contains(&size)
}

pub(crate) fn verifies(digest: &[u8], data: &[u8]) -> bool {
    if !valid(digest, data.len() as u64) {
        return false;
    }
    let mut leaves = data.chunks(LEAF as usize).map(leaf);
    fold(&mut leaves, 0, digest[0]) == digest[1..]
}

pub(crate) fn leaf(data: &[u8]) -> Hash {
    Sha256::digest(data).into()
}

fn parent(left: Hash, right: Hash) -> Hash {
    Sha256::new().chain_update(left).chain_update(right).finalize().into()
}

// Pad missing subtrees by folding zero leaves to the required height.
pub(crate) fn fold(nodes: &mut impl ExactSizeIterator<Item = Hash>, base: u8, levels: u8) -> Hash {
    if nodes.len() == 0 {
        return (0..base + levels).fold([0; 32], |h, _| parent(h, h));
    }
    if levels == 0 {
        return nodes.next().unwrap();
    }
    let left = fold(nodes, base, levels - 1);
    parent(left, fold(nodes, base, levels - 1))
}

pub(crate) fn layer_root(layer: &[u8], base: u8) -> Option<Hash> {
    if layer.is_empty() || !layer.len().is_multiple_of(32) || base > MAX_HEIGHT {
        return None;
    }
    let mut nodes = layer.as_chunks::<32>().0.iter().copied();
    let levels = nodes.len().next_power_of_two().ilog2() as u8;
    Some(fold(&mut nodes, base, levels))
}
