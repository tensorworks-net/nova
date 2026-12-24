//! Where volunteers put copies, and what an outage removes.
use crate::{lookup::all_miss, median, rng::Rng, TARGET};
use serde::Serialize;

const GROUPS: usize = 4096;
const COPIES: usize = TARGET as usize;

fn portion(n: usize, share: f64) -> usize {
    (n as f64 * share).round_ties_even() as usize
}

#[derive(Serialize, Debug)]
pub struct Reachability {
    pub peers: u64,
    pub visible: u64,
    pub copies: u64,
    pub trials: u64,
    pub sampled_hit: f64,
    pub sampled_attempts: f64,
    pub hit: f64,
    pub independent_1gib: f64,
    pub grouped_16_prefixes: f64,
    pub independent_log10_1gib: f64,
}

/// Uniform distinct hosts per unit, asked in the requester's peer order.
pub fn reachability(rng: &mut Rng, peers: u64, visible: u64, copies: u64, trials: u64) -> Reachability {
    assert!(trials > 0 && copies > 0 && copies <= peers && visible <= peers);
    let (mut misses, mut attempts) = (0u64, 0u64);
    for _ in 0..trials {
        let rank = *rng.sample(peers as usize, copies as usize).iter().min().unwrap() as u64;
        misses += u64::from(rank >= visible);
        attempts += (rank + 1).min(visible);
    }
    let miss = all_miss(peers, visible, copies);
    let hit = 1. - miss;
    Reachability {
        peers,
        visible,
        copies,
        trials,
        sampled_hit: 1. - misses as f64 / trials as f64,
        sampled_attempts: attempts as f64 / trials as f64,
        hit,
        independent_1gib: hit.powf(1024.),
        grouped_16_prefixes: hit.powf(16.),
        independent_log10_1gib: 1024. * (-miss).ln_1p() / 10f64.ln(),
    }
}

#[derive(Serialize, Debug)]
pub struct Subscriptions {
    pub peers: usize,
    pub indexes: usize,
    pub follows: usize,
    pub skew: bool,
    pub zero: usize,
    pub under_three: usize,
    pub median: f64,
    pub max: u64,
}

/// How many catalogs have enough followers even for ideal full mirrors. With `skew`, the top 1% take 80%.
pub fn subscriptions(rng: &mut Rng, peers: usize, indexes: usize, follows: usize, skew: bool) -> Subscriptions {
    let (popular, top) = (indexes / 100, follows * 4 / 5);
    assert!(follows <= indexes && (!skew || (top <= popular && follows - top <= indexes - popular)));
    let mut counts = vec![0u64; indexes];
    for _ in 0..peers {
        if skew {
            rng.sample(popular, top).into_iter().for_each(|i| counts[i] += 1);
            rng.sample(indexes - popular, follows - top).into_iter().for_each(|i| counts[popular + i] += 1);
        } else {
            rng.sample(indexes, follows).into_iter().for_each(|i| counts[i] += 1);
        }
    }
    Subscriptions {
        peers,
        indexes,
        follows,
        skew,
        zero: counts.iter().filter(|n| **n == 0).count(),
        under_three: counts.iter().filter(|n| **n < TARGET).count(),
        max: *counts.iter().max().unwrap(),
        median: median(&mut counts),
    }
}

#[derive(Serialize, Debug)]
pub struct Outage {
    pub peers: usize,
    pub groups: usize,
    pub gib_per_group: u64,
    pub coordinated: bool,
    pub outage: f64,
    pub runs: usize,
    pub missing_median: f64,
    pub missing_min: u64,
    pub missing_max: u64,
    pub below_median: f64,
}

/// 4,096 equal subtrees with capacity for three copies.
pub fn outage(seed: u64, coordinated: bool, outage: f64, runs: usize) -> Outage {
    let peers = COPIES * GROUPS;
    let (mut rng, mut failures) = (Rng::new(seed), Rng::new(seed + 1));
    let (mut missing, mut below) = (vec![], vec![]);
    for _ in 0..runs {
        let choices: Vec<_> = (0..peers).map(|i| if coordinated { i % GROUPS } else { rng.below(GROUPS) }).collect();
        let mut live = tally(&choices);
        for i in failures.sample(peers, portion(peers, outage)) {
            live[choices[i]] -= 1;
        }
        missing.push(gaps(&live, 1));
        below.push(gaps(&live, TARGET));
    }
    Outage {
        peers,
        groups: GROUPS,
        gib_per_group: 256,
        coordinated,
        outage,
        runs,
        missing_min: *missing.iter().min().unwrap(),
        missing_max: *missing.iter().max().unwrap(),
        missing_median: median(&mut missing),
        below_median: median(&mut below),
    }
}

fn tally(choices: &[usize]) -> Vec<u64> {
    let mut live = vec![0; GROUPS];
    choices.iter().for_each(|g| live[*g] += 1);
    live
}
fn gaps(live: &[u64], wanted: u64) -> u64 {
    live.iter().filter(|n| **n < wanted).count() as u64
}

#[derive(Serialize, Debug)]
pub struct Replacement {
    pub indexes: usize,
    pub volunteers: usize,
    pub groups: usize,
    pub gib_per_group: u64,
    pub outage: f64,
    pub correlated: bool,
    pub coordinated: bool,
    pub departed: u64,
    pub missing: u64,
    pub below: u64,
    pub missing_after_replacement: u64,
    pub below_after_replacement: u64,
    pub refill_payload_bytes: u128,
}

/// One 256 GiB subtree per contributor and 4,096 subtrees per index. Newcomers replace those who left.
/// A correlated outage removes every copy of the affected subtrees.
pub fn replacement(seed: u64, indexes: usize, outage: f64, coordinated: bool, correlated: bool) -> Replacement {
    let n = COPIES * GROUPS;
    let (mut rng, mut losses) = (Rng::new(seed), Rng::new(seed + 1));
    let mut r = Replacement {
        indexes,
        volunteers: n * indexes,
        groups: GROUPS * indexes,
        gib_per_group: 256,
        outage,
        correlated,
        coordinated,
        departed: 0,
        missing: 0,
        below: 0,
        missing_after_replacement: 0,
        below_after_replacement: 0,
        refill_payload_bytes: 0,
    };
    for _ in 0..indexes {
        let prefixes: Vec<_> = (0..n).map(|i| if coordinated { i % GROUPS } else { rng.below(GROUPS) }).collect();
        let mut departed =
            losses.sample(if correlated { GROUPS } else { n }, portion(if correlated { GROUPS } else { n }, outage));
        if correlated {
            let mut bad = vec![false; GROUPS];
            departed.iter().for_each(|g| bad[*g] = true);
            departed = (0..n).filter(|i| bad[i % GROUPS]).collect();
        }
        let mut live = tally(&prefixes);
        departed.iter().for_each(|i| live[prefixes[*i]] -= 1);
        r.departed += departed.len() as u64;
        r.missing += gaps(&live, 1);
        r.below += gaps(&live, TARGET);
        for i in &departed {
            live[if coordinated { prefixes[*i] } else { rng.below(GROUPS) }] += 1;
        }
        r.missing_after_replacement += gaps(&live, 1);
        r.below_after_replacement += gaps(&live, TARGET);
    }
    r.refill_payload_bytes = u128::from(r.departed) * (256 << 30);
    r
}

#[derive(Serialize, Debug)]
pub struct Volunteers {
    pub method: &'static str,
    pub original_peers: usize,
    pub cold_indexes: usize,
    pub extra_slots: u64,
    pub zero: usize,
    pub under_three: usize,
    pub remaining_deficit: u64,
}

/// One extra volunteer slot per peer, for the least popular 99% of indexes.
pub fn volunteers(peers: usize, seed: u64) -> Vec<Volunteers> {
    let cold = peers - peers / 100;
    let mut counts = vec![0u64; cold];
    let mut rng = Rng::new(seed);
    for _ in 0..peers {
        rng.sample(cold, 2).into_iter().for_each(|i| counts[i] += 1);
    }
    let before: u64 = counts.iter().sum();
    let spend = |method, choices: usize| {
        let mut actual = counts.clone();
        let mut rng = Rng::new(seed + 1);
        if method == "ideal" {
            let mut slots = peers;
            for level in 0..TARGET {
                for n in actual.iter_mut().filter(|n| **n == level) {
                    if slots > 0 {
                        *n += 1;
                        slots -= 1;
                    }
                }
            }
        } else if choices > 0 {
            for _ in 0..peers {
                let mut best = rng.below(cold);
                for _ in 1..choices {
                    let other = rng.below(cold);
                    if actual[other] < actual[best] {
                        best = other;
                    }
                }
                actual[best] += 1;
            }
        }
        Volunteers {
            method,
            original_peers: peers,
            cold_indexes: cold,
            extra_slots: actual.iter().sum::<u64>() - before,
            zero: actual.iter().filter(|n| **n == 0).count(),
            under_three: actual.iter().filter(|n| **n < TARGET).count(),
            remaining_deficit: actual.iter().map(|n| TARGET.saturating_sub(*n)).sum(),
        }
    };
    [("none", 0), ("random", 1), ("two_choices", 2), ("eight_choices", 8), ("ideal", 0)]
        .map(|(method, choices)| spend(method, choices))
        .into()
}
