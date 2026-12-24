//! LAN announcement traffic at one listener.
use crate::CAP;
use nova_core::model::{ANNOUNCE_INTERVAL, BATCH, DISCOVERY, PING_INTERVAL};
use serde::Serialize;

/// Ethernet, IPv4 and UDP bytes around each datagram, with preamble and gap.
pub const FRAME: u64 = 38 + 20 + 8;

fn hello() -> u64 {
    format!("{DISCOVERY} HELLO {:016x} 50000", 0).len() as u64
}
fn want() -> u64 {
    format!("{DISCOVERY} WANT {:016x} {:064x} 0 {:064x}", 0, 0, 0).len() as u64
}
/// A u64 challenge is nearly always 19 or 20 digits. The ticket in a PING is as long as the seal in its PONG.
fn ping() -> u64 {
    format!("{DISCOVERY} PING {:016x} {} {:032x}", 0, u64::MAX, 0).len() as u64
}

/// The first design, for comparison. Every message goes to the multicast group and the broadcast address, once per two-second tick.
/// A listener therefore hears one HELLO a second from each peer.
#[derive(Serialize, Debug)]
pub struct Unbatched {
    pub peers: u64,
    pub topics: u64,
    pub incoming_per_second: u64,
    pub payload_mbps: f64,
    pub verified_wants_per_second: u64,
}

pub fn unbatched(peers: u64, topics: u64) -> Unbatched {
    Unbatched {
        peers,
        topics,
        incoming_per_second: peers * (1 + topics),
        payload_mbps: (peers * (hello() + topics * want()) * 8) as f64 / 1e6,
        verified_wants_per_second: peers.min(CAP as u64) * topics,
    }
}

/// Head announcements in batches, with HELLO still sent both ways on every tick.
#[derive(Serialize, Debug)]
pub struct Batched {
    pub peers: u64,
    pub topics: u64,
    pub announced: u64,
    pub previous_incoming_per_second: u64,
    pub incoming_per_second: u64,
    pub stable_cycle_seconds: u64,
    pub busy_cycle_bound_seconds: u64,
    pub payload_mbps: f64,
}

pub fn batched(peers: u64, topics: u64) -> Batched {
    let batch = topics.min(BATCH as u64);
    let tick = ANNOUNCE_INTERVAL.as_secs();
    Batched {
        peers,
        topics,
        announced: batch,
        previous_incoming_per_second: peers * (1 + topics),
        incoming_per_second: peers * (1 + batch),
        stable_cycle_seconds: tick * topics.div_ceil(BATCH as u64),
        busy_cycle_bound_seconds: tick * topics.div_ceil(BATCH as u64 / 2),
        payload_mbps: (peers * (hello() + batch * want()) * 8) as f64 / 1e6,
    }
}

/// Load with no recent changes, when each topic is announced about once in 60 ticks. HELLO and WANT alternate between
/// multicast and broadcast, and verified peers are pinged once per `PING_INTERVAL`, which also renews their proof.
#[derive(Serialize, Debug)]
pub struct Idle {
    pub peers: u64,
    pub topics: u64,
    pub old_packets: u64,
    pub packets: f64,
    pub mbps: f64,
    pub old_mbps: f64,
    pub cycle_seconds: u64,
    /// PINGs and PONGs exchanged with the peer table, which announcements alone leave out.
    pub liveness_packets: f64,
    /// The same when every tick pinged the whole table.
    pub old_liveness_packets: u64,
    /// Announcements and liveness, including headers.
    pub wire_mbps: f64,
}

pub fn idle(peers: u64, topics: u64) -> Idle {
    let old = batched(peers, topics);
    let per_tick = (topics as f64 / 60.).min(BATCH as f64);
    // This node hears a PONG for each of its PINGs. Other tables hold it equally often, and ping it as often.
    let exchanges = 2 * peers.min(CAP as u64);
    let liveness = exchanges as f64 / PING_INTERVAL.as_secs_f64();
    let hellos = 1. / ANNOUNCE_INTERVAL.as_secs_f64();
    let announced = peers as f64 * (hellos * (hello() + FRAME) as f64 + per_tick * (want() + FRAME) as f64);
    Idle {
        peers,
        topics,
        old_packets: old.incoming_per_second,
        packets: peers as f64 * (hellos + per_tick),
        mbps: peers as f64 * (hellos * hello() as f64 + per_tick * want() as f64) * 8. / 1e6,
        old_mbps: old.payload_mbps,
        cycle_seconds: 2 * 60.max(topics.div_ceil(BATCH as u64)),
        liveness_packets: liveness,
        old_liveness_packets: exchanges / ANNOUNCE_INTERVAL.as_secs(),
        wire_mbps: (announced + liveness * (ping() + FRAME) as f64) * 8. / 1e6,
    }
}
