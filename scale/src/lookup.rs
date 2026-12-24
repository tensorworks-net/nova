//! Finding a holder through the peer table, referrals or a LAN question.
use crate::CAP;
use nova_core::model::MAX_OFFERS;
use serde::Serialize;

/// Probability that `k` distinct draws from `n` all avoid a set of `visible`.
pub fn all_miss(n: u64, visible: u64, k: u64) -> f64 {
    (0..k).map(|i| n.saturating_sub(visible + i) as f64 / (n - i) as f64).product()
}

#[derive(Serialize, Debug)]
pub struct Reach {
    pub peers: u64,
    pub holders: u64,
    pub same_lan: f64,
    pub loss: f64,
    pub visible: f64,
    pub referrals: f64,
    pub find_given_miss: f64,
    pub find_or_scan: f64,
}

/// Independent referrals, and four UDP deliveries per lookup: FIND, HERE, PING and PONG.
pub fn reach(peers: u64, holders: u64, loss: f64, same_lan: f64) -> Reach {
    const CONTACTS: i32 = 8;
    let miss = all_miss(peers, peers.min(CAP as u64), holders);
    let nobody = (1. - same_lan * (1. - loss).powi(4)).powf(holders as f64);
    Reach {
        peers,
        holders,
        same_lan,
        loss,
        visible: 1. - miss,
        referrals: 1. - miss.powi(CONTACTS + 1),
        find_given_miss: 1. - nobody,
        find_or_scan: 1. - miss * nobody,
    }
}

#[derive(Serialize, Debug)]
pub struct Replies {
    pub holders: u64,
    pub rounds: Vec<u64>,
    pub loss: f64,
    pub requests: f64,
    pub offers: f64,
    pub miss: f64,
}

/// Each round asks one holder in `rounds[i]` and runs only if the earlier ones failed. A lookup follows up
/// `MAX_OFFERS` offers in all, and challenges a holder once.
pub fn replies(holders: u64, rounds: &[u64], loss: f64) -> Replies {
    let heard = 1. - loss;
    let unanswered = 1. - heard * heard;
    // Weight of having failed so far with `i` offers followed up.
    let mut failed = [0f64; MAX_OFFERS + 1];
    failed[0] = 1.;
    let (mut requests, mut offers) = (0., 0.);
    for divisor in rounds {
        let asked = 1. / *divisor as f64;
        requests += failed.iter().sum::<f64>();
        offers += failed.iter().sum::<f64>() * holders as f64 * heard * asked;
        let mut next = [0f64; MAX_OFFERS + 1];
        for (used, weight) in failed.iter().enumerate().filter(|(_, w)| **w > 0.) {
            let room = MAX_OFFERS - used;
            let n = holders.saturating_sub(used as u64);
            let mut rest = 1.;
            for new in 0..room {
                let p = binomial(n, new as u64, heard * heard * asked);
                rest -= p;
                next[used + new] += weight * p * unanswered.powi(new as i32);
            }
            next[MAX_OFFERS] += weight * rest.max(0.) * unanswered.powi(room as i32);
        }
        failed = next;
    }
    Replies { holders, rounds: rounds.to_vec(), loss, requests, offers, miss: failed.iter().sum() }
}

fn binomial(n: u64, k: u64, p: f64) -> f64 {
    if k > n {
        return 0.;
    }
    if p >= 1. {
        return f64::from(k == n);
    }
    let ways: f64 = (0..k).map(|i| (n - i) as f64 / (i + 1) as f64).product();
    ways * p.powf(k as f64) * ((n - k) as f64 * (-p).ln_1p()).exp()
}
