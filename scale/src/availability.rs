//! Simultaneous outages, given exactly k offline hosts chosen uniformly.
use crate::rng::Rng;
use std::collections::BTreeSet;

/// Exact binomial coefficient, or `None` past u128.
pub fn choose(n: u64, k: u64) -> Option<u128> {
    if k > n {
        return Some(0);
    }
    (0..u128::from(k.min(n - k))).try_fold(1u128, |c, i| Some(c.checked_mul(u128::from(n) - i)? / (i + 1)))
}

/// An exact probability in lowest terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ratio {
    pub top: u128,
    pub bottom: u128,
}
impl Ratio {
    pub fn new(top: u128, bottom: u128) -> Self {
        let (mut a, mut b) = (top, bottom);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Self { top: top / a, bottom: bottom / a }
    }
    pub fn value(self) -> f64 {
        self.top as f64 / self.bottom as f64
    }
}

/// Disjoint replica groups, plus hosts mirroring everything.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub groups: u64,
    pub copies: u64,
    pub mirrors: u64,
}
impl Layout {
    pub fn hosts(&self) -> u64 {
        self.groups * self.copies + self.mirrors
    }

    /// Exact probability of any gap. Errors on impossible outages and results too large for u128.
    pub fn gap(&self, offline: u64) -> Result<Ratio, String> {
        let n = self.hosts();
        if self.groups < 1 || self.copies < 1 || offline > n {
            return Err("invalid layout or outage size".into());
        }
        if offline < self.copies + self.mirrors {
            return Ok(Ratio::new(0, 1));
        }
        // A gap needs every mirror and at least one full group to fail. Alternate signs in separate sums.
        let (mut plus, mut minus) = (0u128, 0u128);
        let large = || format!("{self:?} is too large for exact arithmetic");
        for j in 1..=((offline - self.mirrors) / self.copies).min(self.groups) {
            let forced = self.mirrors + j * self.copies;
            let term = choose(self.groups, j)
                .zip(choose(n - forced, offline - forced))
                .and_then(|(a, b)| a.checked_mul(b))
                .ok_or_else(large)?;
            let side = if j % 2 == 1 { &mut plus } else { &mut minus };
            *side = side.checked_add(term).ok_or_else(large)?;
        }
        Ok(Ratio::new(plus - minus, choose(n, offline).ok_or_else(large)?))
    }
}

/// Average over layouts when each unit draws distinct hosts on its own.
pub fn independent(n: u64, copies: u64, units: u64, offline: u64) -> Result<f64, String> {
    if copies < 1 || copies > n || units < 1 || offline > n {
        return Err("invalid layout or outage size".into());
    }
    let p = if offline < copies { 0. } else { crate::lookup::all_miss(n, n - offline, copies) };
    Ok(if p == 1. { 1. } else { -(units as f64 * (-p).ln_1p()).exp_m1() })
}

/// Smallest outage exposing a gap, and every distinct failure set of that size.
pub fn first_gap(holders: &[Vec<u32>]) -> (usize, BTreeSet<BTreeSet<u32>>) {
    let sets: BTreeSet<BTreeSet<u32>> = holders.iter().map(|h| h.iter().copied().collect()).collect();
    let size = sets.iter().map(BTreeSet::len).min().unwrap_or(0);
    (size, sets.into_iter().filter(|s| s.len() == size).collect())
}

/// Failures at each outage size over random orders of departure. The last holder to leave decides each unit's gap.
pub fn sample_outages(holders: &[Vec<u32>], seed: u64, trials: u64) -> Vec<u64> {
    let hosts: Vec<u32> = holders.iter().flatten().copied().collect::<BTreeSet<_>>().into_iter().collect();
    let units: Vec<Vec<usize>> =
        holders.iter().map(|h| h.iter().map(|id| hosts.binary_search(id).unwrap()).collect()).collect();
    let mut rank: Vec<usize> = (1..=hosts.len()).collect();
    let mut rng = Rng::new(seed);
    let mut counts = vec![0; hosts.len() + 1];
    for _ in 0..trials {
        rng.shuffle(&mut rank);
        // A unit nobody holds is already missing with every host online.
        let first = units.iter().map(|u| u.iter().map(|i| rank[*i]).max().unwrap_or(0)).min().unwrap_or(hosts.len());
        counts[first] += 1;
    }
    let mut total = 0;
    counts
        .iter()
        .map(|n| {
            total += n;
            total
        })
        .collect()
}
