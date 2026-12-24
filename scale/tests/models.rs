//! The models against exact results, brute force, conservation laws and the limits `nova-core` enforces.
use nova_core::{model, replication::Policy};
use nova_scale::{
    announce::idle,
    availability::{choose, first_gap, independent, sample_outages, Layout, Ratio},
    durability::{loss, sampled_loss},
    gossip::{self, Spread},
    groups,
    lookup::{all_miss, reach, replies},
    placement::{reachability, replacement, subscriptions, volunteers},
    rng::Rng,
    search::{exhaustive, ranked, routed},
    storage::{storage, Library},
    table::{self, Lan},
    tree::{overflow, shape},
    CAP, DEFAULT_BUDGET, LEAF, MAX_FILES, RANGE, TARGET,
};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Six standard errors, plus one event for rare outcomes.
fn agrees(sampled: f64, exact: f64, trials: u64) -> bool {
    let n = trials as f64;
    (sampled - exact).abs() <= 6. * (exact * (1. - exact) / n).sqrt() + 1. / n
}

#[test]
fn defaults_match_the_library() {
    let policy = Policy::default();
    assert_eq!((policy.target as u64, policy.budget), (TARGET, Some(DEFAULT_BUDGET)));
    assert_eq!(model::ROUNDS.map(|(bits, _)| 1u64 << bits), [4096, 64, 1]);
}

#[test]
fn random_streams_match_cpython() {
    // Expected values from CPython 3's random.Random.
    let mut r = Rng::new(0);
    assert_eq!([r.unit(), r.unit(), r.unit()], [0.8444218515250481, 0.7579544029403025, 0.420571580830845]);
    assert_eq!([(); 4].map(|_| r.below(4096)), [2121, 3980, 3317, 2484]);
    assert_eq!(r.sample(12, 5), [7, 5, 9, 3, 2]);
    assert_eq!(r.sample(1_000_000, 6), [295_528, 146_534, 792_518, 99_437, 648_406, 838_234]);
    let mut items: Vec<_> = (0..8).collect();
    r.shuffle(&mut items);
    assert_eq!(items, [2, 0, 3, 1, 6, 5, 7, 4]);
    assert_eq!(r.next_u64(), 1_360_307_757_430_227_195);
    // A seed wider than 32 bits.
    assert_eq!(Rng::new((1 << 40) + 7).unit(), 0.6137037779936511);
    let mut all = r.sample(500, 500);
    all.sort_unstable();
    assert_eq!(all, (0..500).collect::<Vec<_>>());
}

#[test]
fn leaf_overflow_is_the_binomial_tail() {
    for p in [0.4, 0.5, 0.6] {
        let ways = |i: i32| (0..i).map(|j| f64::from(256 - j) / f64::from(j + 1)).product::<f64>();
        let tail: f64 = (129..=256).map(|i| ways(i) * f64::powi(p, i) * f64::powi(1. - p, 256 - i)).sum();
        assert!((overflow(256, p) - tail).abs() < 1e-9);
    }
    assert_eq!((overflow(LEAF, 1.), overflow(LEAF + 1, 1.)), (0., 1.));
}

/// Build trees from random keys rather than trusting the recorded ones alone.
#[test]
fn tree_shape_matches_random_keys() {
    fn build(keys: &[u64], depth: u32) -> (u64, u64) {
        if depth > 0 && keys.len() as u64 <= LEAF {
            return (0, 1);
        }
        let digit = |k: &u64| (k >> (60 - 4 * depth)) & 15;
        let parts = keys.chunk_by(|a, b| digit(a) == digit(b)).map(|part| build(part, depth + 1));
        parts.fold((1, 0), |sum, (b, l)| (sum.0 + b, sum.1 + l))
    }
    assert_eq!((shape(0), shape(1)), ((0, 1), (1, 1)));
    let mut rng = Rng::new(1);
    for files in [5usize, 40, 1500, 2100, 3000, 60_000] {
        let runs = 200_000 / files.max(1000);
        let (mut branches, mut leaves) = (0, 0);
        for _ in 0..runs {
            let mut keys: Vec<_> = (0..files).map(|_| rng.next_u64()).collect();
            keys.sort_unstable();
            let (b, l) = build(&keys, 0);
            branches += b;
            leaves += l;
        }
        let (b, l) = shape(files as u64);
        let near =
            |total: u64, model: u64| (total as f64 / runs as f64 - model as f64).abs() <= 1. + 0.04 * model as f64;
        assert!(near(branches, b) && near(leaves, l), "{files}: {branches}/{runs} {b}, {leaves}/{runs} {l}");
    }
}

#[test]
fn search_designs_improve_in_order() {
    for files in [1000, 100_000, 50_000_000] {
        let (old, new, now) = (exhaustive(files, 1024), routed(files, 1024), ranked(files));
        assert_eq!((old.nodes, old.have), (new.nodes, new.previous_have));
        assert!(new.broad_have * 1024 == old.have && now.have < new.broad_have);
        assert!(now.zero_hit_objects < new.broad_zero_hit_objects);
    }
    assert!(exhaustive(1000, 1).one_blackhole_extra_seconds.is_none());
}

#[test]
fn storage_accounting() {
    let library =
        |files, file_bytes, indexes, peers, dedup| storage(Library { files, file_bytes, indexes, peers, dedup });
    let data = library(1 << 40, RANGE, 1, 10_000, 1).unwrap();
    assert!(data.exceeds_index_limit && data.files_per_index > MAX_FILES);
    assert_eq!(data.logical_bytes, 1 << 60);
    assert!(data.max_ranges_per_index_single_bounded_pass < TARGET * data.ranges);
    assert_eq!(library(1 << 38, 4096, 1024, 1, 1).unwrap().three_copy_floor_per_peer, 9 << 50);
    let duplicate = library(1 << 30, RANGE, 1024, 10_000, 16).unwrap();
    assert_eq!((duplicate.ranges, duplicate.publish_inserts), (1 << 26, 1 << 31));
    // Past u64.
    assert_eq!(library(1 << 42, 1 << 30, 1 << 20, 10, 1).unwrap().logical_bytes, 1 << 72);
    for (files, bytes, indexes, peers, dedup) in [
        (10, 4096, 3, 1, 1),
        (10, 5000, 1, 1, 1),
        (10, 0, 1, 1, 1),
        (10, 4096, 0, 1, 1),
        (10, 4096, 1, 0, 1),
        (10, 4096, 1, 1, 0),
    ] {
        assert!(library(files, bytes, indexes, peers, dedup).is_err());
    }
}

#[test]
fn idle_traffic_includes_liveness() {
    let small = idle(500, 1);
    assert_eq!((small.liveness_packets, small.old_liveness_packets), (1000. / 30., 500));
    assert!(small.wire_mbps > small.mbps);
    // The table bounds liveness, so only announcements grow with the LAN.
    assert_eq!(idle(100_000, 1).old_liveness_packets, CAP as u64);
}

// Peer table

#[test]
fn table_fills_and_holds() {
    for peers in [1, 100, 1000, 5000] {
        let full = table::simulate(&mut Rng::new(3), Lan { peers, ..Default::default() });
        assert_eq!((full.steady_min, full.live[&240]), (peers.min(CAP), peers.min(CAP)));
        assert_eq!(full.unique_verified, peers.min(CAP), "a stable LAN never replaces verified peers");
        assert_eq!(full.history.len() as u64, table::SECONDS + 1);
        assert!(full.history.iter().all(|c| c.iter().sum::<usize>() <= CAP));
        assert!(full.history.windows(2).all(|w| w[1][2] >= w[0][2]));
    }
}

#[test]
fn table_without_replies_stays_empty() {
    for lan in [Lan { loss: 1., ..Default::default() }, Lan { unreachable: 1., ..Default::default() }] {
        let none = table::simulate(&mut Rng::new(0), lan);
        assert_eq!((none.steady_min, none.unique_verified), (0, 0));
    }
}

#[test]
fn unreachable_hosts_do_not_keep_places() {
    let peers = 800;
    let some = table::simulate(&mut Rng::new(5), Lan { peers, unreachable: 0.25, ..Default::default() });
    // The table has room for all, so exactly the reachable hosts verify.
    assert!(agrees(some.unique_verified as f64 / 800., 0.75, 800));
    // Their failing checks still occupy the workers, so some proofs lapse before they are renewed.
    assert!(some.steady_min < some.unique_verified && some.steady_min > some.unique_verified / 2);
    // On a crowded LAN reachable peers take every place.
    let crowded = table::simulate(&mut Rng::new(5), Lan { unreachable: 0.25, ..Default::default() });
    assert_eq!(crowded.live[&240], CAP);
}

/// Found by this model: checks slower than an entry's two-second grace period were wasted on evicted entries,
/// and the table drained to 11 verified peers.
#[test]
fn slow_checks_do_not_drain_a_full_table() {
    for seed in 0..3 {
        let slow = table::simulate(&mut Rng::new(seed), Lan { probe_ms: 250., ..Default::default() });
        assert!(slow.steady_min > CAP * 9 / 10, "{:?}", slow.live);
    }
}

/// A lost HELLO or PONG brings back frequent pings, so loss alone does not empty the table.
#[test]
fn packet_loss_does_not_drop_peers() {
    let lossy = table::simulate(&mut Rng::new(8), Lan { peers: 500, loss: 0.1, ..Default::default() });
    assert!(lossy.steady_mean > 495., "{}", lossy.steady_mean);
}

#[test]
fn departed_peers_leave_the_table() {
    let busy = table::simulate(&mut Rng::new(8), Lan { peers: 500, churn: 0.05, ..Default::default() });
    assert!(busy.unique_verified > 2000 && busy.steady_min > 400 && busy.steady_mean <= 625.);
    let calm = table::simulate(&mut Rng::new(8), Lan { peers: 500, ..Default::default() });
    assert_eq!(calm.unique_verified, 500);
    // Rare pings must not keep a silent peer longer: eight seconds and up to one tick, as when every tick pinged.
    assert!(busy.longest_stale_seconds > 6. && busy.longest_stale_seconds <= 10., "{}", busy.longest_stale_seconds);
    assert!(calm.steady_pings < 500. / 25. && calm.steady_pings > 500. / 35., "{}", calm.steady_pings);
    assert_eq!(calm.steady_checks, 0., "sealed PONGs renew every proof");
}

// Propagation

fn check_order(run: &gossip::Outcome, leaves: Option<f64>) {
    let mut have: HashMap<usize, (f64, u32)> = [(0, (0., 0))].into();
    let mut spans: BTreeMap<usize, Vec<(f64, i32)>> = BTreeMap::new();
    for u in &run.updates {
        let (since, hop) = have[&u.from];
        assert!(since <= u.start && u.start < u.done && u.hop == hop + 1, "{u:?}");
        assert!(u.from != 0 || leaves.is_none_or(|at| u.done <= at), "served after leaving: {u:?}");
        assert!(have.insert(u.peer, (u.done, u.hop)).is_none(), "updated twice: {u:?}");
        spans.entry(u.from).or_default().extend([(u.start, 1), (u.done, -1)]);
    }
    for edges in spans.values_mut() {
        edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut open = 0;
        for (_, change) in edges {
            open += *change;
            assert!(open as usize <= model::MAX_CLIENTS);
        }
    }
    assert_eq!((run.updated, have.len()), (run.updates.len(), run.updates.len() + 1));
}

#[test]
fn versions_spread_through_followers_that_have_them() {
    for (followers, lan) in [(1, 2), (50, 51), (1000, 1001), (1000, 20_000)] {
        let run = gossip::simulate(&mut Rng::new(2), Spread { followers, lan, ..Default::default() });
        check_order(&run, None);
        assert_eq!(run.updated, followers);
        assert!(run.seconds_to_50 <= run.seconds_to_90 && run.seconds_to_99 <= run.seconds_to_all);
        assert_eq!(run.forwarders > 0, followers > model::MAX_CLIENTS);
    }
}

#[test]
fn versions_outlive_the_publisher() {
    let leaves = Some(1.);
    let run =
        gossip::simulate(&mut Rng::new(4), Spread { pull_ms: 1000., publisher_leaves: leaves, ..Default::default() });
    check_order(&run, leaves);
    assert_eq!(run.updated, 1000);
    assert!(run.from_publisher < model::MAX_CLIENTS);
    // Nobody finished in time, so the version is gone.
    let early = Spread { pull_ms: 1000., publisher_leaves: Some(0.1), ..Default::default() };
    let lost = gossip::simulate(&mut Rng::new(4), early);
    assert_eq!((lost.updated, lost.seconds_to_50, lost.seconds_to_all), (0, None, None));
}

#[test]
fn heavy_loss_delays_but_does_not_strand() {
    let run = gossip::simulate(&mut Rng::new(6), Spread { followers: 200, lan: 201, loss: 0.9, ..Default::default() });
    check_order(&run, None);
    assert_eq!(run.updated, 200);
    let clean = gossip::simulate(&mut Rng::new(6), Spread { followers: 200, lan: 201, ..Default::default() });
    assert!(run.seconds_to_all > clean.seconds_to_all);
}

#[test]
fn sparse_followers_on_a_huge_lan_can_be_stranded() {
    // Each table holds about one of the 100 followers, too few to connect them all.
    let run = gossip::simulate(&mut Rng::new(1), Spread { followers: 100, lan: 100_000, ..Default::default() });
    check_order(&run, None);
    assert!(run.updated < 100 && run.seconds_to_all.is_none());
}

#[test]
fn runs_repeat_for_a_seed() {
    let spread = Spread { loss: 0.2, topics: 50, ..Default::default() };
    let run = |seed| gossip::simulate(&mut Rng::new(seed), spread).updates;
    assert!(run(1) == run(1) && run(1) != run(2));
    let lan = Lan { peers: 3000, loss: 0.2, churn: 0.01, unreachable: 0.1, ..Default::default() };
    let table = |seed| table::simulate(&mut Rng::new(seed), lan).history;
    assert!(table(1) == table(1) && table(1) != table(2));
}

// Placement

#[test]
fn groups_place_distinct_members_across_domains() {
    let mut rng = Rng::new(9);
    for sizes in [vec![1], vec![1, 1], vec![3, 1, 5], vec![2; 6], vec![2; 7], vec![1; 30]] {
        let domains = groups::members(&mut rng, &sizes);
        let count: usize = sizes.iter().sum();
        for target in [1, 2, 3, 5, 40] {
            for _ in 0..300 {
                let owners = model::place(&domains, target, rng.next_u64());
                assert_eq!(owners.len(), target.min(count));
                assert_eq!(owners.iter().collect::<HashSet<_>>().len(), owners.len());
                let homes: HashSet<_> =
                    owners.iter().map(|id| domains.iter().position(|d| d.contains(id)).unwrap()).collect();
                assert_eq!(homes.len(), target.min(domains.len()));
            }
        }
    }
}

#[test]
fn group_outages_and_balance() {
    let even = groups::group(&mut Rng::new(1), &[4; 6], 3, 20_000);
    assert_eq!((even.min_domains, even.gone_after_two_domains), (3, 0.));
    assert!(even.load_max < 1.1 && even.load_min > 0.9);
    // Domains share copies equally, so a lone member carries its whole domain's share.
    let uneven = groups::group(&mut Rng::new(1), &[1, 1, 10, 10], 3, 20_000);
    assert!((uneven.load_max - 5.5).abs() < 0.2);
    let pair = groups::group(&mut Rng::new(1), &[8, 8], 3, 2000);
    assert_eq!((pair.gone_after_one_domain, pair.gone_after_two_domains), (0., 1.));
    // Every copy on the departed domain has to move, so less would be a counting error.
    for g in [&even, &uneven] {
        assert!(g.moved_when_domain_leaves >= g.departed_domain_share - 0.02);
    }
}

#[test]
fn coordinated_replacements_restore_every_subtree() {
    for outage in [0., 0.1, 0.25, 1.] {
        let run = replacement(0, 2, outage, true, true);
        assert_eq!(run.missing * TARGET, run.departed);
        assert_eq!((run.missing, run.below), (run.below, run.missing), "every copy in a subtree leaves together");
        assert_eq!((run.missing_after_replacement, run.below_after_replacement), (0, 0));
    }
    let random = replacement(0, 2, 0.1, false, false);
    assert!(replacement(0, 2, 0., false, false).missing > 0 && random.below_after_replacement > 0);
    assert_eq!(random.refill_payload_bytes, u128::from(random.departed) << 38);
}

#[test]
fn volunteer_choice() {
    let [before, random, two, eight, ideal] = volunteers(1000, 53).try_into().unwrap();
    for v in [&random, &two, &eight, &ideal] {
        assert!(v.extra_slots <= v.original_peers as u64);
        assert!(v.remaining_deficit + v.extra_slots >= before.remaining_deficit);
        assert!(v.remaining_deficit >= (v.under_three + 2 * v.zero) as u64);
    }
    assert_eq!(ideal.remaining_deficit + ideal.extra_slots, before.remaining_deficit);
    assert!(ideal.remaining_deficit <= eight.remaining_deficit && eight.remaining_deficit <= two.remaining_deficit);
    assert!(two.remaining_deficit < random.remaining_deficit);
}

#[test]
fn followers_are_conserved() {
    for skew in [false, true] {
        let s = subscriptions(&mut Rng::new(3), 2000, 1000, 10, skew);
        assert!(s.zero <= s.under_three && s.median <= s.max as f64);
        // The mean is 20, and 80% of follows go to ten indexes with skew.
        assert_eq!(s.max > 1000, skew);
    }
}

// Finding a holder

#[test]
fn misses_are_hypergeometric() {
    for (n, visible, k) in [(20, 5, 3), (20, 0, 3), (20, 18, 3), (1000, 100, 8), (9, 9, 1), (5, 1, 0)] {
        let exact = choose(n - visible, k).unwrap() as f64 / choose(n, k).unwrap() as f64;
        assert!((all_miss(n, visible, k) - exact).abs() < 1e-12);
    }
    let r = reachability(&mut Rng::new(2), 5000, 1024, 3, 50_000);
    assert!(agrees(r.sampled_hit, r.hit, r.trials));
    assert_eq!(reachability(&mut Rng::new(2), 10, 10, 3, 100).sampled_hit, 1.);
}

#[test]
fn lookups() {
    assert_eq!(reach(100, 3, 1., 0.).visible, 1.);
    assert_eq!(reach(10_000, 0, 0., 1.).find_or_scan, 0.);
    assert_eq!(reach(10_000, 1, 0.5, 1.).find_given_miss, 0.0625);
    for loss in [0., 0.1, 0.9] {
        let (far, near) = (reach(10_000, 3, loss, 0.), reach(10_000, 3, loss, 1.));
        assert_eq!(far.visible, far.find_or_scan);
        assert!(near.visible <= near.find_or_scan && near.visible <= near.referrals);
    }
}

#[test]
fn staged_questions_match_a_simulation() {
    let rounds = [4096, 64, 1];
    assert_eq!(replies(0, &rounds, 0.).requests, 3.);
    assert_eq!(replies(1, &rounds, 0.).offers, 1.);
    for holders in [1, 3, 100, 1000, 10_000, 100_000] {
        let r = replies(holders, &rounds, 0.);
        assert!(r.miss < 1e-12 && r.offers < 25.);
    }
    let (trials, loss) = (40_000, 0.6);
    for (holders, rounds) in [(1, &[1][..]), (3, &[4, 1]), (40, &[16, 2, 1]), (200, &[8, 1])] {
        let mut rng = Rng::new(holders);
        let (mut missed, mut asked) = (0, 0);
        for _ in 0..trials {
            let mut challenged = HashSet::new();
            let mut found = false;
            for divisor in rounds {
                asked += 1;
                for h in 0..holders {
                    // FIND and HERE arrive, the holder selects itself, and an offer slot is free.
                    let offered = rng.below(*divisor as usize) == 0 && !rng.chance(loss) && !rng.chance(loss);
                    if offered && challenged.len() < model::MAX_OFFERS && challenged.insert(h) {
                        found |= !rng.chance(loss) && !rng.chance(loss);
                    }
                }
                if found {
                    break;
                }
            }
            missed += u64::from(!found);
        }
        let r = replies(holders, rounds, loss);
        assert!(agrees(missed as f64 / trials as f64, r.miss, trials), "{holders}: {missed} {}", r.miss);
        assert!((asked as f64 / trials as f64 - r.requests).abs() < 0.03);
    }
}

// Outages

#[test]
fn outage_boundaries() {
    let set = |ids: &[u32]| ids.iter().copied().collect();
    assert_eq!(first_gap(&[vec![1, 1], vec![1, 2]]), (1, [set(&[1])].into()));
    assert_eq!(first_gap(&[vec![], vec![2]]).0, 0);
    let layout = Layout { groups: 16, copies: 3, mirrors: 0 };
    let zero = Ok(Ratio::new(0, 1));
    assert_eq!(layout.gap(2), zero);
    assert!(layout.gap(32).unwrap().value() < 1.);
    assert_eq!((layout.gap(33), layout.gap(48)), (Ok(Ratio::new(1, 1)), Ok(Ratio::new(1, 1))));
    let mirrored = Layout { mirrors: 1, ..layout };
    assert_eq!((mirrored.gap(3), mirrored.gap(4)), (zero, Ok(Ratio::new(16, choose(49, 4).unwrap()))));
    assert!(layout.gap(49).is_err() && Layout { groups: 0, ..layout }.gap(0).is_err());
    assert!(Layout { groups: 100_000, copies: 3, mirrors: 0 }.gap(150_000).is_err(), "no silent overflow");
    assert_eq!(independent(48, 3, 1000, 2), Ok(0.));
    assert!((independent(6, 3, 2, 3).unwrap() - (1. - f64::powi(19. / 20., 2))).abs() < 1e-12);
    assert_eq!(independent(48, 3, 1, 48), Ok(1.));
    assert!(independent(2, 3, 1, 1).is_err() && independent(48, 3, 0, 1).is_err());
}

#[test]
fn exact_outages_match_enumeration() {
    for (groups, copies, mirrors) in [(1, 1, 0), (4, 1, 0), (3, 3, 0), (4, 2, 1), (2, 4, 2), (3, 3, 2)] {
        let layout = Layout { groups, copies, mirrors };
        let n = layout.hosts();
        let mut bad = vec![0; n as usize + 1];
        for mask in 0u64..1 << n {
            let down = |from: u64, count: u64| (from..from + count).all(|i| mask & (1 << i) != 0);
            let gap = down(groups * copies, mirrors) && (0..groups).any(|g| down(g * copies, copies));
            bad[mask.count_ones() as usize] += u128::from(gap);
        }
        for k in 0..=n {
            assert_eq!(layout.gap(k), Ok(Ratio::new(bad[k as usize], choose(n, k).unwrap())), "{layout:?} {k}");
        }
    }
}

#[test]
fn sampled_outages_match_exact_ones() {
    // Any number of copies, not only three.
    for (groups, copies) in [(6u32, 1u32), (8, 2), (16, 3), (5, 4)] {
        let holders: Vec<Vec<u32>> = (0..groups).map(|g| (0..copies).map(|c| 100 * c + g).collect()).collect();
        let trials = 50_000;
        let failed = sample_outages(&holders, 1, trials);
        assert!(failed.is_sorted() && *failed.last().unwrap() == trials);
        let layout = Layout { groups: groups.into(), copies: copies.into(), mirrors: 0 };
        for (k, count) in failed.iter().enumerate() {
            let exact = layout.gap(k as u64).unwrap().value();
            assert!(agrees(*count as f64 / trials as f64, exact, trials), "{groups}x{copies} at {k}");
        }
    }
    assert_eq!(sample_outages(&[vec![], vec![1]], 1, 10), [10, 10], "an unheld unit is missing from the start");
}

#[test]
fn loss_over_time() {
    // One copy cannot be repaired, and without repair copies are independent.
    let gone = |days: f64, life: f64| 1. - (-days / life).exp();
    assert!((loss(1, 100., 1., 365.) - gone(365., 100.)).abs() < 1e-9);
    assert!((loss(3, 100., 1e12, 50.) - gone(50., 100.).powi(3)).abs() < 1e-8);
    assert_eq!(loss(3, 100., 1., 0.), 0.);
    // Two copies: the chain's mean time to loss is (3a + b) / 2a² for departure rate a and repair rate b.
    let (a, b) = (1f64 / 180., 1f64 / 0.25);
    let mean = (3. * a + b) / (2. * a * a);
    assert!((loss(2, 180., 0.25, 365.) / gone(365., mean) - 1.).abs() < 0.01);
    for (copies, life, repair) in [(2, 20., 5.), (3, 30., 7.), (4, 30., 15.)] {
        let sampled = sampled_loss(&mut Rng::new(copies as u64), copies, life, repair, 365., 40_000);
        assert!(agrees(sampled, loss(copies, life, repair, 365.), 40_000), "{copies} copies: {sampled}");
    }
    assert!(loss(4, 180., 1., 365.) < loss(3, 180., 1., 365.) && loss(3, 180., 1., 365.) < loss(3, 180., 7., 365.));
}
