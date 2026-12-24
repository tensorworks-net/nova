//! Loss over time, when hosts leave for good and replacements copy from the survivors.
//!
//! Each of n copies is lost at rate 1/lifetime. Each missing copy is replaced at rate 1/repair, while any
//! copy survives. The publisher is offline. Departures are independent, so shared causes make the real risk higher.
use crate::rng::Rng;
use serde::Serialize;

#[derive(Serialize, Clone, Copy, Debug)]
pub struct Durability {
    pub copies: usize,
    pub lifetime_days: f64,
    pub repair_days: f64,
    pub years: f64,
    pub subtrees: u64,
    /// Chance of losing one given subtree.
    pub loss_one: f64,
    /// Chance of losing at least one of `subtrees`.
    pub loss_any: f64,
}

type Matrix = Vec<Vec<f64>>;

fn multiply(a: &Matrix, b: &Matrix) -> Matrix {
    let n = a.len();
    (0..n).map(|i| (0..n).map(|j| (0..n).map(|k| a[i][k] * b[k][j]).sum()).collect()).collect()
}

/// Exact chance that all copies are gone after `days`. State i has i copies, and state 0 is absorbing.
pub fn loss(copies: usize, lifetime: f64, repair: f64, days: f64) -> f64 {
    assert!(copies > 0 && lifetime > 0. && repair > 0. && days >= 0.);
    let n = copies + 1;
    let (down, up) = (|i: usize| i as f64 / lifetime, |i: usize| (copies - i) as f64 / repair);
    let fastest = (1..n).map(|i| down(i) + up(i)).fold(0., f64::max);
    // Uniformize a short step, where few jumps matter, then square. Every term is positive, so nothing cancels.
    let doublings = (fastest * days * 4.).max(1.).log2().ceil() as i32;
    let jumps = fastest * days / 2f64.powi(doublings);
    let mut jump = vec![vec![0.; n]; n];
    jump[0][0] = 1.;
    for i in 1..n {
        jump[i][i - 1] = down(i) / fastest;
        if i < copies {
            jump[i][i + 1] = up(i) / fastest;
        }
        jump[i][i] = (1. - jump[i].iter().sum::<f64>()).max(0.);
    }
    let mut power: Matrix = (0..n).map(|i| (0..n).map(|j| f64::from(i == j)).collect()).collect();
    let mut step = vec![vec![0.; n]; n];
    let mut weight = (-jumps).exp();
    for k in 1..=24 {
        for (s, p) in step.iter_mut().flatten().zip(power.iter().flatten()) {
            *s += weight * p;
        }
        power = multiply(&power, &jump);
        weight *= jumps / f64::from(k);
    }
    for _ in 0..doublings {
        step = multiply(&step, &step);
    }
    step[copies][0].min(1.)
}

pub fn durability(copies: usize, lifetime_days: f64, repair_days: f64, years: f64, subtrees: u64) -> Durability {
    let loss_one = loss(copies, lifetime_days, repair_days, years * 365.25);
    let loss_any = -(subtrees as f64 * (-loss_one).ln_1p()).exp_m1();
    Durability { copies, lifetime_days, repair_days, years, subtrees, loss_one, loss_any }
}

/// Share of `trials` that lose every copy within `days`, by simulating each departure and repair.
pub fn sampled_loss(rng: &mut Rng, copies: usize, lifetime: f64, repair: f64, days: f64, trials: u64) -> f64 {
    let mut lost = 0u64;
    for _ in 0..trials {
        let (mut live, mut now) = (copies, 0.);
        while live > 0 {
            let (down, up) = (live as f64 / lifetime, (copies - live) as f64 / repair);
            now -= (-rng.unit()).ln_1p() / (down + up);
            if now > days {
                break;
            }
            if rng.unit() * (down + up) < down {
                live -= 1;
            } else {
                live += 1;
            }
        }
        lost += u64::from(live == 0);
    }
    lost as f64 / trials as f64
}
