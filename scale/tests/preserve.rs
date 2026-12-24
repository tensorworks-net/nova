//! Checks of the preservation-group simulation.
use nova_core::model::place;
use nova_scale::{preserve::*, rng::Rng};
use std::collections::HashSet;

fn harsh() -> Network {
    Network {
        sites: 4,
        hosts_per_site: 2,
        parts: 128,
        terabytes: 16.,
        host_years: 0.05,
        site_years: 2.,
        replace_days: 0.5,
        ..Network::default()
    }
}

/// Weighted futures must give the loss rate that plain histories show where losses are common enough to count.
#[test]
fn weighted_futures_match_counted_losses() {
    let effort = Effort { runs: 80, years: 1., forks: 1 };
    let copies = |terabytes| Network { terabytes, ..harsh() };
    let parity = Network { pieces: 4, needed: 2, ..harsh() };
    std::thread::scope(|s| {
        for (n, rules) in [(copies(24.), BEFORE), (copies(96.), SCATTERED), (parity, BEFORE), (parity, SCATTERED)] {
            s.spawn(move || {
                let r = survival(5, n, rules, effort);
                let (seen, expected) = (r.seen as f64, r.loss_per_year * r.years);
                let slack = 4. * (expected + (r.error * r.years).powi(2)).sqrt();
                println!("{rules:?} needed {} seen {seen} expected {expected:.1} slack {slack:.1}", n.needed);
                assert!(seen > 50., "too few losses to compare: {seen}");
                assert!((seen - expected).abs() < slack, "{rules:?} {n:?}: {seen} seen, {expected} expected");
            });
        }
    });
}

/// One part, two copies, three hosts: a loss needs the other holder to fail before the third host has a copy.
#[test]
fn two_copies_on_three_hosts_match_the_formula() {
    let n = Network {
        sites: 3,
        hosts_per_site: 1,
        parts: 1,
        terabytes: 1.,
        pieces: 2,
        site_years: f64::INFINITY,
        reboots_per_year: 0.,
        site_outages_per_year: 0.,
        ..Network::default()
    };
    // Eight seconds of silence, half a probe interval on average, then the copy.
    let window = 8. + 30. + n.terabytes * 1e12 / (n.network * 1e6);
    let expected = 2. / n.host_years.powi(2) * window / (365.25 * 86400.);
    for rules in [SHIPPED, SCATTERED] {
        let r = survival(3, n, rules, Effort { runs: 40, years: 200., forks: 20 });
        let slack = 4. * r.error;
        println!("{rules:?} {:e} ±{:e}, formula {expected:e}", r.loss_per_year, r.error);
        assert!(r.error < expected / 15. && (r.loss_per_year - expected).abs() < slack);
    }
}

/// The shipped layout keeps parts on few distinct host sets, which is why it survives slow repair.
#[test]
fn layouts_differ_in_the_host_sets_they_use() {
    let mut rng = Rng::new(1);
    let ids: Vec<Vec<(u64, u16)>> = (0..6).map(|s| (0..4).map(|h| (rng.next_u64(), s * 4 + h)).collect()).collect();
    let sites: Vec<Vec<u16>> = ids.iter().map(|s| s.iter().map(|(_, h)| *h).collect()).collect();
    let slots: Vec<u64> = (0..20_000).map(|_| rng.next_u64()).collect();
    let set = |mut hosts: Vec<u16>| {
        hosts.sort_unstable();
        hosts
    };
    let shipped: HashSet<_> = slots.iter().map(|s| set(place(&sites, 3, *s))).collect();
    let scattered: HashSet<_> = slots.iter().map(|s| set(place_scattered(&ids, 3, *s))).collect();
    assert_eq!((shipped.len(), scattered.len()), (8, 20 * 64));
}

/// Losing a member moves its pieces alone, to every other host, and never puts two in one site while others are free.
#[test]
fn scattered_placement_moves_only_what_was_lost() {
    let mut rng = Rng::new(2);
    let full: Vec<Vec<(u64, u16)>> = (0..6).map(|s| (0..4).map(|h| (rng.next_u64(), s * 4 + h)).collect()).collect();
    let mut without = full.clone();
    let (_, gone) = without[2].remove(1);
    let mut takers = HashSet::new();
    for _ in 0..5000 {
        let slot = rng.next_u64();
        let (before, after) = (place_scattered(&full, 3, slot), place_scattered(&without, 3, slot));
        assert_eq!(after.iter().map(|h| h / 4).collect::<HashSet<_>>().len(), 3);
        let new: Vec<_> = after.iter().copied().filter(|h| !before.contains(h)).collect();
        assert_eq!(new.len(), usize::from(before.contains(&gone)));
        takers.extend(new);
    }
    assert_eq!(takers.len(), 23);
}

/// A host that gives notice hands everything over before it goes, and no part has fewer copies meanwhile.
#[test]
fn a_notice_keeps_every_copy() {
    let n = Network { parts: 96, ..Network::default() };
    let s = departure(n, SHIPPED, 4, 5);
    let mut holders: Vec<HashSet<usize>> =
        s.start.iter().map(|p| p.iter().map(|h| usize::from(*h)).collect()).collect();
    assert!(holders.iter().any(|p| p.contains(&5)));
    for c in &s.changes {
        if c.stored {
            holders[c.part].insert(c.host);
        } else {
            holders[c.part].remove(&c.host);
        }
        assert!(holders[c.part].len() >= n.pieces, "{c:?}");
    }
    assert!(holders.iter().all(|p| p.len() == n.pieces && !p.contains(&5)));
}

#[test]
fn announced_departures_do_not_count_as_losses() {
    let n = Network { announced: 1., site_years: f64::INFINITY, ..harsh() };
    let r = survival(6, n, SHIPPED, Effort { runs: 4, years: 1., forks: 1 });
    assert!(r.seen == 0 && r.loss_per_year == 0. && r.destroyed_tb == 0. && r.copied_tb > 100., "{r:?}");
}
