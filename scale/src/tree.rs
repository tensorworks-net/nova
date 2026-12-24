//! Expected shape of the metadata and content trees under uniform keys.
use crate::LEAF;

/// P(Binomial(n, p) > LEAF), summing the smaller tail near the split.
pub fn overflow(n: u64, p: f64) -> f64 {
    let mean = n as f64 * p;
    // Negligible even over a trillion prefixes.
    if n <= LEAF || mean < 16. {
        return 0.;
    }
    if mean > 400. || p == 1. {
        return 1.;
    }
    let step = |k: u64| (n - k + 1) as f64 * p / (k as f64 * (1. - p));
    let mut term = (n as f64 * (-p).ln_1p()).exp();
    let mut total = term;
    for k in 1..=LEAF {
        term *= step(k);
        total += term;
    }
    if mean >= LEAF as f64 {
        return (1. - total).max(0.);
    }
    let (mut tail, mut k) = (0., LEAF);
    while k < n && term > tail * 1e-16 {
        k += 1;
        term *= step(k);
        tail += term;
    }
    tail
}

/// Expected branches and leaves at the default minimum depth of one.
pub fn shape(n: u64) -> (u64, u64) {
    if n == 0 {
        return (0, 1);
    }
    let files = n as f64;
    let mut branches = 1.;
    let mut leaves = -16. * (files * (-1. / 16f64).ln_1p()).exp_m1();
    let mut slots = 16.;
    while files / slots >= 16. && n > LEAF {
        let p = 1. / slots;
        let splits = slots * overflow(n, p);
        // Condition the parent split on an empty child.
        let empty = (files * (-p / 16.).ln_1p()).exp() * overflow(n, 15. * p / (16. - p));
        branches += splits;
        leaves += 15. * splits - 16. * slots * empty;
        slots *= 16.;
    }
    (branches.round_ties_even() as u64, leaves.round_ties_even() as u64)
}

/// Mean objects fetched to reach one record: version, directory, configuration and the path to its leaf.
pub fn mean_path_objects(files: u64) -> f64 {
    let mut depth = 3.;
    for power in 1..12 {
        let p = 16f64.powi(-power);
        let mean = files.saturating_sub(1) as f64 * p;
        if mean < 16. {
            break;
        }
        // The leaf also splits when the other files fill it exactly.
        let mut exactly = 0.;
        if mean < 500. {
            exactly = ((files - 129) as f64 * (-p).ln_1p()).exp();
            for j in 1..129 {
                exactly *= (files - j) as f64 * p / j as f64;
            }
        }
        depth += overflow(files - 1, p) + exactly;
    }
    depth
}
