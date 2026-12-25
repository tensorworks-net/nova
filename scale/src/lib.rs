//! Scale models for Nova. Limits and placement come from `nova-core`, so a protocol change moves the models with it.
pub mod announce;
pub mod availability;
#[cfg(target_os = "linux")]
pub mod bridges;
pub mod compression;
pub mod durability;
pub mod gossip;
pub mod groups;
#[cfg(target_os = "linux")]
pub mod lab;
pub mod lookup;
pub mod nodes;
pub mod placement;
pub mod preserve;
pub mod rng;
#[cfg(target_os = "linux")]
pub mod scenarios;
pub mod search;
pub mod storage;
pub mod suites;
pub mod table;
pub mod trace;
pub mod tree;

use nova_core::{model, protocol};

pub const CAP: usize = model::CAP;
pub const LEAF: u64 = protocol::LEAF as u64;
pub const RANGE: u64 = model::RANGE_BYTES;
pub const MAX_FILES: u64 = model::MAX_INDEX_FILES;
/// `replication::Policy::default().target`, checked by a test.
pub const TARGET: u64 = 3;
/// `replication::Policy::default().budget`, checked by a test.
pub const DEFAULT_BUDGET: u64 = 1_000_000_000;
pub const SEED: u64 = 20_261_221;

/// Mean and median helpers shared by the models.
pub(crate) fn median(values: &mut [u64]) -> f64 {
    values.sort_unstable();
    let n = values.len();
    match n {
        0 => f64::NAN,
        _ if n % 2 == 1 => values[n / 2] as f64,
        _ => (values[n / 2 - 1] + values[n / 2]) as f64 / 2.,
    }
}
