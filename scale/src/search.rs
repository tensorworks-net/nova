//! Requests needed to search one catalog, for each search design that was measured.
use crate::tree::{mean_path_objects, shape};
use serde::Serialize;

/// The first design: every leaf asks every peer.
#[derive(Serialize, Debug)]
pub struct Exhaustive {
    pub files: u64,
    pub peers: u64,
    pub leaves: u64,
    pub nodes: u64,
    pub have: u64,
    pub search: u64,
    pub miss_objects: u64,
    pub all_manifests_lost_objects: u64,
    pub ideal_1ms_seconds: f64,
    pub one_blackhole_extra_seconds: Option<f64>,
}

pub fn exhaustive(files: u64, peers: u64) -> Exhaustive {
    let (branches, leaves) = shape(files);
    let nodes = branches + leaves;
    let batches = leaves.div_ceil(4);
    Exhaustive {
        files,
        peers,
        leaves,
        nodes,
        have: leaves * peers,
        search: leaves,
        miss_objects: nodes,
        all_manifests_lost_objects: nodes + files * peers,
        ideal_1ms_seconds: (nodes + batches * (peers.div_ceil(8) + 1)) as f64 / 1000.,
        one_blackhole_extra_seconds: (peers > 1).then_some(batches as f64 * 1.499),
    }
}

/// The second design: the peer that served the tree answers first.
#[derive(Serialize, Debug)]
pub struct Routed {
    pub files: u64,
    pub peers: u64,
    pub leaves: u64,
    pub nodes: u64,
    pub exact_mean_objects: f64,
    pub previous_have: u64,
    pub broad_have: u64,
    pub broad_search: u64,
    pub broad_zero_hit_objects: u64,
    pub outage_have: u64,
    pub outage_objects: u64,
    pub broad_ideal_1ms_seconds: f64,
}

pub fn routed(files: u64, peers: u64) -> Routed {
    let (branches, leaves) = shape(files);
    let nodes = branches + leaves;
    Routed {
        files,
        peers,
        leaves,
        nodes,
        exact_mean_objects: mean_path_objects(files),
        previous_have: leaves * peers,
        broad_have: leaves,
        broad_search: leaves,
        broad_zero_hit_objects: nodes,
        outage_have: leaves * peers.min(8),
        outage_objects: nodes + files * peers.min(2),
        broad_ideal_1ms_seconds: (nodes + 2 * leaves.div_ceil(4)) as f64 / 1000.,
    }
}

/// The current design: one ranked request to a peer holding the whole catalog.
#[derive(Serialize, Debug)]
pub struct Ranked {
    pub files: u64,
    pub have: u64,
    pub top: u64,
    /// Objects read when nothing matches. Each hit adds its manifest and proof path.
    pub zero_hit_objects: u64,
    /// Requests saved against the second design.
    pub saved: u64,
}

pub fn ranked(files: u64) -> Ranked {
    let before = routed(files, 1);
    let zero_hit_objects = before.exact_mean_objects.round_ties_even() as u64 - 1;
    let old = before.broad_have + before.broad_search + before.broad_zero_hit_objects;
    Ranked { files, have: 1, top: 1, zero_hit_objects, saved: old.saturating_sub(zero_hit_objects + 2) }
}
