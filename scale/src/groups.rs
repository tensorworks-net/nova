//! Preservation groups, using the placement function that `nova-core` ships.
use crate::rng::Rng;
use nova_core::model::place;
use serde::Serialize;
use std::collections::HashSet;

/// Member IDs by failure domain, in the canonical order: IDs sorted within a domain, domains by first ID.
pub fn members(rng: &mut Rng, sizes: &[usize]) -> Vec<Vec<u64>> {
    let mut domains: Vec<Vec<u64>> = sizes.iter().map(|n| (0..*n).map(|_| rng.next_u64()).collect()).collect();
    domains.iter_mut().for_each(|d| d.sort_unstable());
    canonical(domains)
}
fn canonical(mut domains: Vec<Vec<u64>>) -> Vec<Vec<u64>> {
    domains.retain(|d| !d.is_empty());
    domains.sort_unstable_by_key(|d| d[0]);
    domains
}

#[derive(Serialize, Debug)]
pub struct Group {
    pub domains: usize,
    pub members: usize,
    pub target: usize,
    pub keys: usize,
    /// Fewest distinct domains holding any key.
    pub min_domains: usize,
    /// Heaviest member's share of copies against an even split.
    pub load_max: f64,
    pub load_min: f64,
    /// Share of keys with no copy left when one or two whole domains go offline, for the worst choice.
    pub gone_after_one_domain: f64,
    pub gone_after_two_domains: f64,
    /// Share of all copies placed on a different member after one leaves, and the share that had to move.
    pub moved_when_member_leaves: f64,
    pub moved_when_domain_leaves: f64,
    pub moved_when_domain_joins: f64,
    pub departed_domain_share: f64,
}

pub fn group(rng: &mut Rng, sizes: &[usize], target: usize, keys: usize) -> Group {
    assert!(keys > 0 && target > 0 && sizes.iter().any(|n| *n > 0));
    let domains = members(rng, sizes);
    let count: usize = domains.iter().map(Vec::len).sum();
    let slots: Vec<u64> = (0..keys).map(|_| rng.next_u64()).collect();
    let layout = |d: &[Vec<u64>]| slots.iter().map(|s| place(d, target, *s)).collect::<Vec<_>>();
    let before = layout(&domains);
    let home = |id: &u64| domains.iter().position(|d| d.contains(id)).unwrap();
    let homes: Vec<HashSet<usize>> = before.iter().map(|owners| owners.iter().map(home).collect()).collect();
    let copies: usize = before.iter().map(Vec::len).sum();

    let mut ids: Vec<u64> = before.iter().flatten().copied().collect();
    ids.sort_unstable();
    let loads: Vec<usize> = ids.chunk_by(|a, b| a == b).map(<[u64]>::len).collect();
    let even = copies as f64 / count as f64;
    let least = if loads.len() < count { 0 } else { *loads.iter().min().unwrap() };

    let gone = |lost: &[usize]| homes.iter().filter(|h| h.iter().all(|d| lost.contains(d))).count();
    let d = domains.len();
    let one = (0..d).map(|a| gone(&[a])).max().unwrap_or(0);
    let two = (0..d).flat_map(|a| (a + 1..d).map(move |b| [a, b])).map(|pair| gone(&pair)).max().unwrap_or(one);

    let moved = |after: Vec<Vec<Vec<u64>>>| {
        let runs = after.len().max(1);
        let total: usize = after
            .into_iter()
            .map(|next| {
                let placed = layout(&next);
                placed.iter().zip(&before).map(|(n, b)| n.iter().filter(|id| !b.contains(id)).count()).sum::<usize>()
            })
            .sum();
        total as f64 / (runs * copies) as f64
    };
    let without_member = (0..d)
        .filter(|_| count > 1)
        .map(|i| {
            let mut next = domains.clone();
            next[i].pop();
            canonical(next)
        })
        .collect();
    let without_domain = (0..d)
        .filter(|_| d > 1)
        .map(|i| {
            let mut next = domains.clone();
            next.remove(i);
            next
        })
        .collect();
    let mut joined = domains.clone();
    joined.push(vec![rng.next_u64()]);
    Group {
        domains: d,
        members: count,
        target,
        keys,
        min_domains: homes.iter().map(HashSet::len).min().unwrap(),
        load_max: *loads.iter().max().unwrap() as f64 / even,
        load_min: least as f64 / even,
        gone_after_one_domain: one as f64 / keys as f64,
        gone_after_two_domains: two as f64 / keys as f64,
        moved_when_member_leaves: moved(without_member),
        moved_when_domain_leaves: moved(without_domain),
        moved_when_domain_joins: moved(vec![canonical(joined)]),
        departed_domain_share: 1. / d as f64,
    }
}
