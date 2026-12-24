//! Tree, inventory and replica sizes for large libraries.
use crate::{tree::shape, CAP, DEFAULT_BUDGET, LEAF, MAX_FILES, RANGE, TARGET};
use serde::Serialize;

#[derive(Clone, Copy, Debug)]
pub struct Library {
    pub files: u64,
    pub file_bytes: u64,
    pub indexes: u64,
    pub peers: u64,
    pub dedup: u64,
}

#[derive(Serialize, Debug)]
pub struct Storage {
    pub files: u64,
    pub file_bytes: u64,
    pub logical_bytes: u128,
    pub peers: u64,
    pub indexes: u64,
    pub dedup: u64,
    pub files_per_index: u64,
    pub exceeds_index_limit: bool,
    pub ranges: u64,
    pub metadata_nodes: u64,
    pub content_nodes: u64,
    pub publish_inserts: u64,
    pub spool_key_bytes_per_index: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_per_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_inventory_per_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broad_inventory_per_index: Option<u64>,
    pub three_copy_floor_per_peer: u128,
    pub default_budgets_needed: u128,
    pub max_ranges_per_index_single_bounded_pass: u64,
}

/// Equal indexes, unique manifests, identical file sizes, duplicates within an index only.
pub fn storage(lib: Library) -> Result<Storage, String> {
    let Library { files, file_bytes, indexes, peers, dedup } = lib;
    if indexes == 0 || peers == 0 || dedup == 0 || !files.is_multiple_of(indexes * dedup) {
        return Err("files must divide evenly among indexes and duplicates, with at least one peer".into());
    }
    if file_bytes == 0 || !file_bytes.is_multiple_of(4096) {
        return Err("file size must be a positive multiple of 4096".into());
    }
    let unique = files / dedup;
    let per_file = file_bytes.div_ceil(RANGE);
    let ranges = unique * per_file;
    let (mb, ml) = shape(files / indexes);
    let (cb, cl) = shape(ranges / indexes);
    let content = u128::from(unique) * u128::from(file_bytes) + 4096 * u128::from(ranges);
    let replicas = u128::from(TARGET) * (4096 * u128::from(files) + content);
    Ok(Storage {
        files,
        file_bytes,
        logical_bytes: u128::from(files) * u128::from(file_bytes),
        peers,
        indexes,
        dedup,
        files_per_index: files / indexes,
        exceeds_index_limit: files / indexes > MAX_FILES,
        ranges,
        metadata_nodes: (mb + ml) * indexes,
        content_nodes: (cb + cl) * indexes,
        publish_inserts: files * (1 + per_file),
        spool_key_bytes_per_index: (65 * (u128::from(files) + u128::from(ranges)) / u128::from(indexes)) as u64,
        inventory_per_index: Some(ml * peers.min(CAP as u64)),
        previous_inventory_per_index: None,
        broad_inventory_per_index: None,
        three_copy_floor_per_peer: replicas.div_ceil(u128::from(peers)),
        default_budgets_needed: replicas.div_ceil(u128::from(DEFAULT_BUDGET)),
        max_ranges_per_index_single_bounded_pass: peers * 1_000_000 * LEAF,
    })
}

impl Storage {
    /// Inventory requests before and after leaves stopped asking every peer.
    pub fn compared(mut self) -> Self {
        self.previous_inventory_per_index = self.inventory_per_index.take();
        self.broad_inventory_per_index = Some(shape(self.files_per_index).1);
        self
    }
}
