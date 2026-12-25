//! The recorded model runs. Every row has its own random stream, so adding a scenario leaves the others unchanged.
use crate::{
    announce, availability as outage, compression, durability, gossip, groups, lookup, placement, preserve,
    rng::Rng,
    search,
    storage::{storage, Library},
    table, CAP, RANGE,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    sync::Mutex,
};

type Job = Box<dyn Fn() -> String + Send + Sync>;

/// Rows in a fixed order, computed on every core.
#[derive(Default)]
pub struct Suite {
    jobs: Vec<Job>,
}

pub fn line(case: &str, data: &impl Serialize) -> String {
    #[derive(Serialize)]
    struct Row<'a, T> {
        case: &'a str,
        #[serde(flatten)]
        data: &'a T,
    }
    serde_json::to_string(&Row { case, data }).unwrap()
}

/// A stream for one scenario, independent of its position in the suite.
pub fn stream(seed: u64, scenario: &str) -> Rng {
    let hash = scenario.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    Rng::new(seed ^ hash)
}

impl Suite {
    fn add<T: Serialize>(&mut self, case: &'static str, run: impl Fn() -> T + Send + Sync + 'static) {
        self.jobs.push(Box::new(move || line(case, &run())));
    }
    fn many<T: Serialize>(&mut self, case: &'static str, run: impl Fn() -> Vec<T> + Send + Sync + 'static) {
        self.jobs.push(Box::new(move || run().iter().map(|r| line(case, r)).collect::<Vec<_>>().join("\n")));
    }

    pub fn run(self) -> Vec<String> {
        let next = AtomicUsize::new(0);
        let done = Mutex::new(vec![String::new(); self.jobs.len()]);
        std::thread::scope(|scope| {
            for _ in 0..std::thread::available_parallelism().map_or(1, usize::from).min(self.jobs.len()) {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = self.jobs.get(i) else { break };
                    let row = job();
                    done.lock().unwrap()[i] = row;
                });
            }
        });
        done.into_inner().unwrap().iter().flat_map(|rows| rows.lines().map(String::from)).collect()
    }

    fn discovery(&mut self, seed: u64, lan: table::Lan) {
        self.add("discovery", move || table::simulate(&mut stream(seed, &format!("table {lan:?}")), lan));
    }
    fn reachability(&mut self, seed: u64, peers: u64, visible: u64, copies: u64, trials: u64) {
        self.add("availability", move || {
            let name = format!("reach {peers} {visible} {copies}");
            placement::reachability(&mut stream(seed, &name), peers, visible, copies, trials)
        });
    }
    fn subscriptions(&mut self, seed: u64, peers: usize, indexes: usize, skew: bool) {
        self.add("subscriptions", move || {
            let name = format!("subscriptions {peers} {indexes} {skew}");
            placement::subscriptions(&mut stream(seed, &name), peers, indexes, 10, skew)
        });
    }
}

const STRESS: [table::Lan; 4] = {
    let lan = table::Lan { peers: 10_000, probe_ms: 5., loss: 0., churn: 0., unreachable: 0. };
    [
        table::Lan { probe_ms: 250., ..lan },
        table::Lan { unreachable: 0.1, ..lan },
        table::Lan { loss: 0.25, churn: 0.01, ..lan },
        table::Lan { peers: 800, unreachable: 0.25, ..lan },
    ]
};

pub fn baseline(seed: u64, trials: u64) -> Suite {
    let mut s = Suite::default();
    s.add("parameters", move || json!({"seed": seed, "trials": trials, "seconds": table::SECONDS}));
    for peers in [100, 1000, 10_000, 100_000] {
        s.discovery(seed, table::Lan { peers, ..Default::default() });
        let peers = peers as u64;
        for topics in [1, 10, 100, 1000] {
            s.add("traffic", move || announce::unbatched(peers, topics));
        }
        let table = peers.min(CAP as u64);
        let mut visible = vec![table, table * 9 / 10, peers * 9 / 10];
        visible.sort_unstable();
        visible.dedup();
        for visible in visible {
            for copies in [3, 8] {
                s.reachability(seed, peers, visible, copies, trials);
            }
        }
    }
    STRESS.into_iter().for_each(|lan| s.discovery(seed, lan));
    for (peers, indexes) in [(10_000, 10_000), (10_000, 100_000), (100_000, 100_000)] {
        for skew in [false, true] {
            s.subscriptions(seed, peers, indexes, skew);
        }
    }
    for share in [0., 0.1, 0.25] {
        for coordinated in [false, true] {
            s.add("placement", move || placement::outage(seed, coordinated, share, 31));
        }
    }
    for files in
        [1000, 10_000, 32_768, 100_000, 524_288, 1_000_000, 8_388_608, 10_000_000, 1_000_000_000, crate::MAX_FILES]
    {
        for peers in [1, 8, 32, 128, 1024] {
            s.add("query", move || search::exhaustive(files, peers));
        }
    }
    let small = |files, file_bytes, indexes, peers, dedup| Library { files, file_bytes, indexes, peers, dedup };
    for lib in [
        small(1 << 10, 1 << 30, 1, 100, 1),    // TiB
        small(1 << 20, 1 << 30, 1, 10_000, 1), // PiB
        small(1 << 30, 1 << 20, 1, 10_000, 1),
        small(1 << 30, 1 << 20, 1024, 10_000, 1),
        small(1 << 30, 1 << 20, 1024, 10_000, 16),
        small(1 << 38, 4096, 1024, 10_000, 1),
        small(1_000_000_000_000, 4096, 1, 100_000, 1),
        small(1 << 30, 1 << 30, 1, 10_000, 1), // EiB
        small(1 << 30, 1 << 30, 1, 100_000, 1),
        small(1 << 30, 1 << 30, 1024, 100_000, 1),
        small(1 << 40, 1 << 20, 1, 100_000, 1),
        small(1 << 40, 1 << 20, 65_536, 100_000, 1),
    ] {
        s.add("storage", move || storage(lib).unwrap());
    }
    s
}

pub fn after(seed: u64) -> Suite {
    let mut s = Suite::default();
    s.add("parameters", move || json!({ "seed": seed }));
    let catalogs = [1000, 10_000, 100_000, 1_000_000, 10_000_000, 50_000_000, 1_000_000_000, crate::MAX_FILES];
    for files in catalogs {
        for peers in [1, 8, 32, 128, 256, 1024] {
            s.add("search", move || search::routed(files, peers));
        }
    }
    for peers in [1000, 10_000, 100_000, 1_000_000, 2_000_000, 10_000_000] {
        for topics in [1, 10, 100, 1000, 100_000] {
            s.add("traffic", move || announce::batched(peers, topics));
        }
        for copies in [3, 8] {
            for visible in [8, peers.min(CAP as u64)] {
                s.reachability(seed, peers, visible, copies, 100_000);
            }
        }
    }
    let million = table::Lan { peers: 1_000_000, ..Default::default() };
    for lan in [million, table::Lan { loss: 0.25, churn: 0.01, ..million }, table::Lan { unreachable: 0.1, ..million }]
    {
        s.discovery(seed, lan);
    }
    for skew in [false, true] {
        s.subscriptions(seed, 2_000_000, 2_000_000, skew);
    }
    for coordinated in [true, false] {
        for (share, correlated) in [(0., false), (0.1, false), (0.25, false), (0.1, true)] {
            s.add("placement", move || placement::replacement(seed, 64, share, coordinated, correlated));
        }
    }
    let library = |files, file_bytes, indexes, peers, dedup| Library { files, file_bytes, indexes, peers, dedup };
    for lib in [
        library(1 << 30, RANGE, 1024, 10_000, 1),       // PiB
        library(1 << 40, RANGE, 65_536, 100_000, 1),    // EiB
        library(1 << 50, RANGE, 1 << 20, 2_000_000, 1), // ZiB
        library(1 << 50, RANGE, 1 << 20, 2_000_000, 16),
        library(1 << 58, 4096, 1 << 24, 10_000_000, 1), // ZiB of small files
        library(1 << 42, 1 << 30, 1 << 20, 10_000_000, 1), // 4 ZiB
    ] {
        s.add("storage", move || storage(lib).unwrap().compared());
    }
    s
}

pub fn discovery(seed: u64) -> Suite {
    let mut s = Suite::default();
    s.add("parameters", move || json!({ "seed": seed }));
    for peers in [10_000, 100_000, 1_000_000, 10_000_000] {
        for (loss, local) in [(0., 1.), (0.1, 1.), (0.25, 1.), (0.1, 0.01), (0., 0.)] {
            s.add("visibility", move || lookup::reach(peers, 3, loss, local));
        }
        for topics in [1, 10, 100, 1000] {
            s.add("idle", move || announce::idle(peers, topics));
        }
    }
    for holders in [0, 1, 3, 100, 1000, 10_000, 100_000] {
        for rounds in [&[1][..], &[64, 1], &[4096, 64, 1]] {
            for loss in [0., 0.1] {
                s.add("fanout", move || lookup::replies(holders, rounds, loss));
            }
        }
    }
    s.many("volunteers", move || placement::volunteers(2_000_000, seed));
    s
}

/// Behavior the earlier models left out: propagation, group placement, loss over time and ranked search.
pub fn network(seed: u64) -> Suite {
    let mut s = Suite::default();
    s.add("parameters", move || json!({ "seed": seed }));
    let base = gossip::Spread::default();
    let mut spreads = vec![];
    for followers in [10, 100, 1000, 10_000] {
        spreads.push(gossip::Spread { followers, lan: followers + 1, ..base });
    }
    // Followers scattered through a LAN larger than any peer table.
    for lan in [1001, 10_000, 100_000, 1_000_000] {
        for followers in [100, 1000] {
            spreads.push(gossip::Spread { followers, lan, ..base });
        }
    }
    spreads.extend([
        gossip::Spread { pull_ms: 1000., ..base },
        gossip::Spread { loss: 0.25, ..base },
        gossip::Spread { topics: 100, ..base },
        gossip::Spread { pull_ms: 1000., publisher_leaves: Some(1.), ..base },
        gossip::Spread { topics: 100, loss: 0.25, publisher_leaves: Some(1.), ..base },
    ]);
    for spread in spreads {
        s.add("gossip", move || gossip::simulate(&mut stream(seed, &format!("gossip {spread:?}")), spread));
    }
    for (sizes, target) in [
        (vec![1; 3], 2),
        (vec![1; 3], 3),
        (vec![4; 6], 3),
        (vec![4; 7], 3),
        (vec![4; 24], 3),
        (vec![1, 1, 10, 10], 3),
        (vec![8; 2], 3),
        (vec![8; 128], 3),
    ] {
        s.add("group", move || {
            groups::group(&mut stream(seed, &format!("group {sizes:?} {target}")), &sizes, target, 20_000)
        });
    }
    for copies in [2, 3, 4] {
        for lifetime in [30., 180.] {
            for repair in [0.25, 1., 7.] {
                s.add("durability", move || durability::durability(copies, lifetime, repair, 1., 4096));
            }
        }
    }
    for files in [1000, 10_000, 100_000, 1_000_000, 50_000_000, crate::MAX_FILES] {
        s.add("ranked", move || search::ranked(files));
    }
    s
}

/// Repair rules for private preservation groups, against those before December 2026.
/// Compression on every line, what it does to records, and how much more volunteers can keep.
pub fn compression(seed: u64) -> Suite {
    let mut s = Suite::default();
    s.add("parameters", move || json!({ "seed": seed, "ranges": compression::RANGES }));
    for (i, link) in compression::links().into_iter().enumerate() {
        s.add("spread", move || compression::spread(link, &mut stream(seed, &format!("mixed {i}"))));
    }
    s.many("transfer", move || {
        let link = compression::Link { mbit: 50., rtt_ms: 30., lanes: 4, sender: 1., reader: 1., cores: 8 };
        let one = |(name, kind): (&String, _)| compression::compare(name, &[(kind, compression::RANGES)], link);
        let mut rows: Vec<_> = compression::kinds().iter().map(one).collect();
        rows.push(compression::compare("mixed", &compression::mixed(&mut stream(seed, "mixed")), link));
        rows
    });
    s.many("records", || {
        let lines = [(1., 150.), (10., 50.), (50., 50.), (50., 300.), (1000., 1.)];
        [2_000, 100_000]
            .into_iter()
            .flat_map(|n| lines.map(|(mbit, rtt)| compression::small(n, mbit, rtt)))
            .collect::<Vec<_>>()
    });
    s.many("capacity", compression::capacity);
    s
}

pub fn preserve(seed: u64, effort: preserve::Effort, only: Option<&str>) -> Suite {
    use preserve::{Network, Placement, Rules, BEFORE, SCATTERED, SHIPPED};
    let base = Network::default();
    let base_half = Network { announced: 0.5, ..base };
    let mut s = Suite::default();
    s.add("parameters", move || json!({ "seed": seed }));
    let mut cases: Vec<(&'static str, Network, Rules)> = vec![
        ("before", base, BEFORE),
        ("repair at once", base, SHIPPED),
        ("scattered", base, Rules { placement: Placement::Scattered, ..BEFORE }),
        ("repair at once, scattered", base, SCATTERED),
        ("repair at once, fixed roster", base, Rules { placement: Placement::Roster, ..SHIPPED }),
        ("repair at once, 15 min grace", base, Rules { grace_minutes: 15., ..SHIPPED }),
        ("repair at once, 60 min grace", base, Rules { grace_minutes: 60., ..SHIPPED }),
        ("repair at once, scattered, 15 min grace", base, Rules { grace_minutes: 15., ..SCATTERED }),
        ("repair at once, scattered, 60 min grace", base, Rules { grace_minutes: 60., ..SCATTERED }),
        ("repair at once, half announced", base_half, SHIPPED),
        ("before, 4 copies", Network { pieces: 4, ..base }, BEFORE),
        ("repair at once, 4 copies", Network { pieces: 4, ..base }, SHIPPED),
        ("repair at once, 4 copies, half announced", Network { pieces: 4, ..base_half }, SHIPPED),
        ("repair at once, scattered, 4 copies", Network { pieces: 4, ..base }, SCATTERED),
        ("repair at once, 4+2 parity", Network { pieces: 6, needed: 4, ..base }, SHIPPED),
        ("repair at once, 3+3 parity", Network { pieces: 6, needed: 3, ..base }, SHIPPED),
    ];
    // The same comparison on other networks.
    for (name, n) in [
        ("1 TB", Network { terabytes: 1., ..base }),
        ("50 TB", Network { terabytes: 50., ..base }),
        ("fast network", Network { network: 1000., disk: 1000., ..base }),
        ("no reboots", Network { reboots_per_year: 0., site_outages_per_year: 0., ..base }),
        ("hosts last a year", Network { host_years: 1., ..base }),
        ("24 sites of 1", Network { sites: 24, hosts_per_site: 1, ..base }),
        ("4 hosts", Network { sites: 4, hosts_per_site: 1, terabytes: 1., ..base }),
    ] {
        cases.extend([(name, n, BEFORE), (name, n, SHIPPED), (name, n, SCATTERED)]);
    }
    for (name, n, rules) in cases.into_iter().filter(|(name, ..)| only.is_none_or(|o| o == *name)) {
        s.add("survival", move || {
            #[derive(Serialize)]
            struct Row {
                scenario: &'static str,
                #[serde(flatten)]
                result: preserve::Survival,
            }
            let seed = stream(seed, &format!("preserve {n:?} {rules:?}")).next_u64();
            // The scenarios quoted elsewhere get tighter errors.
            let quoted = ["before", "repair at once", "before, 4 copies", "repair at once, 4 copies"].contains(&name);
            let runs = effort.runs * if quoted { 5 } else { 1 };
            Row { scenario: name, result: preserve::survival(seed, n, rules, preserve::Effort { runs, ..effort }) }
        });
    }
    s
}

pub fn results() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("results")
}
pub fn records<T: for<'a> Deserialize<'a>>(name: &str) -> Vec<T> {
    let path = results().join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines().map(|row| serde_json::from_str(row).unwrap_or_else(|e| panic!("{name}: {e} in {row}"))).collect()
}

#[derive(Deserialize)]
pub struct Verified {
    pub case: String,
    pub roles: Vec<u32>,
    pub missing_record: Vec<u32>,
    pub missing_bytes: Vec<u32>,
}
#[derive(Deserialize)]
pub struct Placed {
    pub scenario: String,
    pub volunteers: usize,
    pub missing: u64,
    pub holders: Vec<Vec<u32>>,
}

/// Outage analysis of the recorded loopback layouts, then of ideal ones.
pub fn availability(seed: u64) -> Suite {
    let mut s = Suite::default();
    for r in records::<Verified>("availability/loopback.jsonl") {
        s.jobs.push(Box::new(move || {
            let n = r.roles.len();
            let mut bad: Vec<u32> = r.missing_record.iter().chain(&r.missing_bytes).copied().collect();
            bad.sort_unstable();
            bad.dedup();
            let first = |masks: &[u32]| masks.iter().map(|m| m.count_ones()).min();
            json!({"case": r.case, "servers": n, "first_bytes": first(&r.missing_bytes),
                "first_record": first(&r.missing_record),
                "failed_reads_by_k": (0..=n as u32).map(|k| bad.iter().filter(|m| m.count_ones() == k).count()).collect::<Vec<_>>()})
            .to_string()
        }));
    }
    for r in records::<Placed>("availability/placement.jsonl") {
        s.jobs.push(Box::new(move || {
            let trials = 100_000;
            let (k, failures) = outage::first_gap(&r.holders);
            let all = outage::choose(r.volunteers as u64, k as u64).unwrap();
            json!({"case": r.scenario, "servers": r.volunteers, "first_bytes": k, "bad_subsets": failures.len(),
                "all_subsets": all as u64, "probability": failures.len() as f64 / all as f64, "seed": seed, "trials": trials,
                "sampled_failures_by_k": outage::sample_outages(&r.holders, seed, trials)})
            .to_string()
        }));
    }
    for (groups, copies, mirrors) in
        [(3, 2, 0), (2, 3, 0), (3, 2, 1), (4, 3, 0), (8, 3, 0), (24, 2, 0), (16, 3, 0), (12, 4, 0), (16, 3, 1)]
    {
        s.jobs.push(Box::new(move || {
            let layout = outage::Layout { groups, copies, mirrors };
            let n = layout.hosts();
            json!({"case": "disjoint", "servers": n, "groups": groups, "copies": copies, "mirrors": mirrors,
                "probability_by_k": (0..=n).map(|k| layout.gap(k).unwrap().value()).collect::<Vec<_>>()})
            .to_string()
        }));
    }
    for n in [48, 100, 1000] {
        for units in [1000, 1_000_000, 1_000_000_000] {
            s.jobs.push(Box::new(move || {
                json!({"case": "independent", "servers": n, "units": units, "copies": 3, "offline": 3,
                    "probability": outage::independent(n, 3, units, 3).unwrap()})
                .to_string()
            }));
        }
    }
    s
}
