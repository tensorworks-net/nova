//! Protocol limits and placement for the simulations in `scale/`. Not a stable API.
use crate::{discovery, files, index, net, protocol, sync};
use std::time::Duration;

pub use crate::compression::{Chooser, Taker, STORED};
pub use crate::replication::group::place;

pub const CAP: usize = discovery::CAP;
pub const ANNOUNCE_INTERVAL: Duration = discovery::ANNOUNCE_INTERVAL;
pub const PEER_TIMEOUT: Duration = discovery::PEER_TIMEOUT;
pub const PING_INTERVAL: Duration = discovery::PING_INTERVAL;
pub const RECHECK: Duration = discovery::RECHECK;
pub const PROOF_LIFETIME: Duration = discovery::PROOF_LIFETIME;
pub const RESEAL: Duration = discovery::RESEAL;
pub const PROBE_WORKERS: usize = discovery::PROBE_WORKERS;
pub const PROBE_QUEUE: usize = discovery::PROBE_QUEUE;
pub const SAMPLE: usize = discovery::seed::SAMPLE;
pub const ROUNDS: [(u8, u64); 3] = discovery::find::ROUNDS;
pub const MAX_OFFERS: usize = discovery::find::MAX_OFFERS;
pub const CONNECT_TIMEOUT: Duration = net::CONNECT_TIMEOUT;
pub const MAX_CLIENTS: usize = net::MAX_CLIENTS;
pub const BATCH: usize = sync::cache::BATCH;
pub const RETRY: Duration = sync::RETRY;
pub const RANGE_BYTES: u64 = files::RANGE_BYTES;
pub const MAX_INDEX_FILES: u64 = index::MAX_INDEX_FILES;
pub const DISCOVERY: &str = protocol::DISCOVERY;

/// Whether a peer counts as online, from the time since its last PONG and HELLO.
pub fn present(answered: Duration, heard: Option<Duration>, verified: bool) -> bool {
    discovery::present(answered, heard, verified)
}

/// Whether a peer is pinged on this tick.
pub fn ping_due(answered: Duration, heard: Option<Duration>, proof: Option<Duration>, waiting: bool) -> bool {
    discovery::ping_due(answered, heard, proof, waiting)
}

/// Wait after the given number of consecutive failed identity probes.
pub fn probe_retry(failures: u32) -> Duration {
    discovery::probe_retry(failures)
}
