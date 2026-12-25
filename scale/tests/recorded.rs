//! Checks of the recorded measurements, and of the models against them. No wall times are compared.
use nova_scale::{
    announce::{batched, idle},
    availability::{choose, first_gap, Layout, Ratio},
    search::{exhaustive, ranked, routed},
    suites::{self, records, Placed, Suite, Verified},
    tree::shape,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

fn rows(name: &str) -> Vec<Value> {
    records(name)
}
fn cases(name: &str, case: &str) -> Vec<Value> {
    rows(name).into_iter().filter(|r| r["case"] == case).collect()
}
fn n(row: &Value, field: &str) -> u64 {
    row[field].as_u64().unwrap_or_else(|| panic!("no {field} in {row}"))
}
fn f(row: &Value, field: &str) -> f64 {
    row[field].as_f64().unwrap_or_else(|| panic!("no {field} in {row}"))
}
fn is(row: &Value, field: &str) -> bool {
    row[field].as_bool().unwrap()
}
fn column(rows: &[Value], field: &str) -> Vec<u64> {
    rows.iter().map(|r| n(r, field)).collect()
}

/// Equal apart from the last bits of floats, which depend on the platform's math library.
fn close(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x.is_f64() || y.is_f64() => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            x == y || (x - y).abs() <= 1e-9 * x.abs().max(y.abs())
        }
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| close(x, y)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| close(v, w)))
        }
        _ => a == b,
    }
}
fn reproduces(suite: Suite, name: &str) {
    let recorded = rows(name);
    let fresh: Vec<Value> = suite.run().iter().map(|r| serde_json::from_str(r).unwrap()).collect();
    assert_eq!(fresh.len(), recorded.len(), "{name}");
    for (a, b) in fresh.iter().zip(&recorded) {
        assert!(close(a, b), "{name} is out of date.\n now {a}\n was {b}");
    }
}

#[test]
fn baseline_model_is_current() {
    reproduces(suites::baseline(nova_scale::SEED, 50_000), "model.jsonl");
}
#[test]
fn after_model_is_current() {
    reproduces(suites::after(nova_scale::SEED), "after/model.jsonl");
}
#[test]
fn discovery_model_is_current() {
    reproduces(suites::discovery(nova_scale::SEED), "discovery/model.jsonl");
}
#[test]
fn availability_model_is_current() {
    reproduces(suites::availability(nova_scale::SEED), "availability/model.jsonl");
}
#[test]
fn network_model_is_current() {
    reproduces(suites::network(nova_scale::SEED), "network/model.jsonl");
}

#[test]
fn compression_model_is_current() {
    reproduces(suites::compression(nova_scale::SEED), "compression/model.jsonl");
}

/// The defaults follow from these.
#[test]
fn compression_pays_off_on_slow_lines_and_stays_out_of_the_way_on_fast_ones() {
    let spreads = cases("compression/model.jsonl", "spread");
    assert_eq!(spreads.len(), 72);
    let at = |row: &Value, policy: &str, i: usize| row[policy][i].as_f64().unwrap();
    for row in &spreads {
        let mbit = f(row, "mbit");
        if mbit <= 50. {
            assert!(at(row, "auto", 2) <= 1.02, "{row}");
            assert!(at(row, "auto", 1) <= 0.7, "{row}");
            assert!(at(row, "auto", 0) <= at(row, "fixed", 0) + 0.03, "{row}");
        }
        // Compressing everything would cost more than half again as much on some of these.
        assert!(at(row, "auto", 2) <= if mbit <= 1000. { 1.07 } else { 1.15 }, "{row}");
    }
    assert!(spreads.iter().any(|row| f(row, "mbit") == 1000. && at(row, "fixed", 2) > 1.5));

    // Larger groups of ranges gain next to nothing, and small objects gain most of it by the hundred.
    let ratio = |file: &str, case: &str, note: &str, codec: &str| {
        let found = rows(file).into_iter().find(|r| r["case"] == case && r["note"] == note && r["codec"] == codec);
        f(&found.unwrap(), "ratio")
    };
    for case in ["text", "programs", "sqlite", "json", "csv"] {
        let of = |note| ratio("compression/ranges.jsonl", case, note, "zstd+3");
        assert!(of("1 MiB with proofs") - of("4 MiB together") < 0.02, "{case}");
    }
    let of = |note| ratio("compression/small.jsonl", "book-fields", note, "zstd+3");
    assert!(of("alone") > 2. * of("128 together") && of("128 together") - of("512 together") < 0.03);
}

#[test]
fn tree_shapes_match_real_keys() {
    for (name, count, largest) in [("server2.jsonl", 8, 10_000_000), ("after/server2.jsonl", 9, 50_000_000)] {
        let checks = cases(name, "occupancy");
        assert_eq!(checks.len(), count);
        assert_eq!(column(&checks, "files").into_iter().max(), Some(largest));
        for r in checks {
            let (branches, leaves) = shape(n(&r, "files"));
            // Variance peaks at the leaf split threshold.
            for (estimate, actual) in [(branches, f(&r, "branches")), (leaves, f(&r, "leaves"))] {
                assert!((estimate as f64 / actual - 1.).abs() < 0.04, "{r}");
            }
        }
    }
}

#[test]
fn exhaustive_requests() {
    for host in ["server1.jsonl", "server2.jsonl"] {
        let loops = cases(host, "loopback");
        assert_eq!(loops.len(), 12);
        for r in loops {
            let q = exhaustive(n(&r, "files"), n(&r, "peers"));
            assert_eq!(q.nodes, n(&r, "nodes"));
            if r["mode"] == "Verify" {
                assert_eq!(n(&r, "have") + n(&r, "search"), 0);
                assert_eq!(n(&r, "objects"), q.nodes + q.files);
                continue;
            }
            assert_eq!(n(&r, "have"), q.have);
            if is(&r, "lost") {
                assert_eq!(n(&r, "objects"), q.all_manifests_lost_objects);
                assert_eq!(n(&r, "missing"), q.files);
            } else {
                assert_eq!(n(&r, "search"), q.search);
                if r["query"] == "id=42" {
                    assert_eq!(n(&r, "objects"), q.nodes + 1);
                }
            }
        }
    }
}

#[test]
fn routed_requests() {
    for host in ["server1", "server2"] {
        let loops = cases(&format!("after/{host}.jsonl"), "loopback");
        assert_eq!(loops.len(), 37);
        for r in loops {
            let cost = routed(n(&r, "files"), n(&r, "peers"));
            let (lost, query) = (is(&r, "lost"), r["query"].as_str().unwrap());
            assert_eq!(n(&r, "nodes"), cost.nodes);
            if query.starts_with("id=") {
                assert_eq!(n(&r, "peer_evaluated") + n(&r, "search") + n(&r, "have"), 0);
                let present = query == "id=42";
                let found = if !present {
                    0
                } else if lost {
                    cost.peers
                } else {
                    1
                };
                assert_eq!(n(&r, "objects"), cost.exact_mean_objects.round() as u64 - 1 + found);
                assert_eq!(n(&r, "missing"), u64::from(present && lost));
                assert_eq!(n(&r, "hits"), u64::from(present && !lost));
            } else if lost {
                assert_eq!((n(&r, "objects"), n(&r, "have")), (cost.outage_objects, cost.outage_have));
                assert_eq!(n(&r, "missing"), cost.files);
            } else {
                assert_eq!((n(&r, "have"), n(&r, "search")), (cost.broad_have, cost.broad_search));
                assert_eq!(n(&r, "missing"), 0);
                if query == "absentword" {
                    assert_eq!(n(&r, "objects"), cost.broad_zero_hit_objects);
                }
            }
        }
    }
}

type Search = (u64, u64, String, String, bool);
fn searches(name: &str) -> BTreeMap<Search, Value> {
    let key = |r: &Value| {
        let text = |k: &str| r[k].as_str().unwrap().to_string();
        (n(r, "files"), n(r, "peers"), text("mode"), text("query"), is(r, "lost"))
    };
    cases(name, "loopback").into_iter().map(|r| (key(&r), r)).collect()
}

#[test]
fn ranked_requests() {
    let (old, new) = (searches("after/server2.jsonl"), searches("discovery/server2.jsonl"));
    assert_eq!(new.len(), 37);
    assert!(new.keys().eq(old.keys()));
    for (key, r) in &new {
        let before = &old[key];
        let (files, _, mode, query, lost) = key;
        for field in ["hits", "missing", "peer_evaluated"] {
            assert_eq!(r[field], before[field], "{key:?}");
        }
        if query.starts_with("id=") || mode == "Verify" {
            assert_eq!(n(r, "top") + n(r, "search") + n(r, "have"), 0);
            assert_eq!(r["objects"], before["objects"]);
        } else if *lost {
            assert_eq!((n(r, "top"), n(r, "have")), (0, n(before, "have") + 1));
            assert_eq!(n(r, "missing"), *files);
        } else {
            let model = ranked(*files);
            assert_eq!((n(r, "have"), n(r, "top"), n(r, "search")), (model.have, model.top, 0));
            assert!(n(r, "objects") < n(before, "objects"));
            if query == "absentword" {
                assert_eq!(n(r, "objects"), model.zero_hit_objects);
            }
        }
    }
}

#[test]
fn late_sources_and_preservation() {
    let late: BTreeMap<String, u64> = cases("after/server2.jsonl", "late_source")
        .iter()
        .map(|r| (r["scenario"].as_str().unwrap().into(), n(r, "objects")))
        .collect();
    let expected = [("cold", 1027), ("learned", 4), ("announced", 4), ("stale", 5), ("stale_broad", 274)];
    assert_eq!(late, expected.map(|(k, v)| (k.to_string(), v)).into());
    let runs = cases("after/server2.jsonl", "preservation");
    let names: BTreeSet<_> = runs.iter().map(|r| r["scenario"].as_str().unwrap()).collect();
    assert_eq!(names, ["isolated", "shared", "assigned", "repair"].into());
    for r in &runs {
        assert_eq!(r["copies"], serde_json::json!(vec![3; 64]));
        assert_eq!(n(r, "missing") + n(r, "below_three"), 0);
        assert!(n(r, "receipts") > 0);
        if r["scenario"] == "repair" {
            assert_eq!(n(r, "lost_before_repair"), 4);
        }
    }
}

#[test]
fn announcement_batches() {
    let gossip = cases("after/server2.jsonl", "gossip");
    assert_eq!(column(&gossip, "followed").into_iter().max(), Some(100_000));
    for r in &gossip {
        assert_eq!(n(r, "announcements"), batched(1000, n(r, "followed")).announced);
    }
    let gossip = cases("discovery/server2.jsonl", "gossip");
    assert_eq!(gossip.len(), 6);
    for r in &gossip {
        let model = idle(60, n(r, "followed"));
        assert_eq!(n(r, "announcements"), n(r, "followed").min(8));
        assert!((model.packets - 30. - f(r, "steady_60_ticks")).abs() < 1e-7);
        assert!(model.packets <= model.old_packets as f64);
    }
}

#[test]
fn catalogs_and_libraries() {
    let published = |name: &str| -> BTreeMap<(u64, u64), (u64, u64, u64)> {
        cases(name, "publish")
            .iter()
            .map(|r| {
                let leaves = (n(&r["metadata"], "leaves"), n(&r["content"], "leaves"), n(r, "new_objects"));
                ((n(r, "files"), n(r, "ranges")), leaves)
            })
            .collect()
    };
    let baseline = published("server1.jsonl");
    assert_eq!(baseline.len(), 6);
    for host in ["server1", "server2"] {
        let name = format!("after/{host}.jsonl");
        assert_eq!(published(&name), baseline);
        assert_eq!(column(&cases(&name, "insert"), "added").iter().sum::<u64>(), 1_000_000);
        assert_eq!(column(&cases(&name, "library"), "indexes").into_iter().max(), Some(5000));
        assert_eq!(cases(&name, "local").len(), 20);
    }
}

#[test]
fn verified_downloads_match_every_outage() {
    let layouts: BTreeMap<&str, (u64, u64, u64)> = [
        ("mirror_2", (1, 2, 0)),
        ("mirror_3", (1, 3, 0)),
        ("split_pairs", (3, 2, 0)),
        ("split_triples", (2, 3, 0)),
        ("publisher_and_pairs", (3, 2, 1)),
    ]
    .into();
    let runs: Vec<Verified> = records("availability/loopback.jsonl");
    assert_eq!(runs.len(), layouts.len() + 2);
    for r in runs {
        let hosts = r.roles.len() as u32;
        let holders: Vec<Vec<u32>> =
            [1, 2, 4].iter().map(|bit| (0..hosts).filter(|i| r.roles[*i as usize] & bit != 0).collect()).collect();
        let missing: BTreeSet<u32> = r.missing_record.iter().chain(&r.missing_bytes).copied().collect();
        for mask in 0..1u32 << hosts {
            let down = |h: &Vec<u32>| h.iter().all(|i| mask & (1 << i) != 0);
            assert_eq!(r.missing_record.contains(&mask), down(&holders[0]), "{} {mask}", r.case);
            assert_eq!(r.missing_bytes.contains(&mask), holders[1..].iter().any(down), "{} {mask}", r.case);
        }
        assert_eq!(first_gap(&holders).0 as u32, missing.iter().map(|m| m.count_ones()).min().unwrap());
        if let Some(&(groups, copies, mirrors)) = layouts.get(r.case.as_str()) {
            for k in 0..=hosts {
                let count = missing.iter().filter(|m| m.count_ones() == k).count() as u128;
                let all = choose(hosts.into(), k.into()).unwrap();
                assert_eq!(Layout { groups, copies, mirrors }.gap(k.into()), Ok(Ratio::new(count, all)));
            }
        }
    }
}

#[test]
fn observed_placement() {
    let runs: Vec<Placed> = records("availability/placement.jsonl");
    let names: BTreeSet<_> = runs.iter().map(|r| r.scenario.as_str()).collect();
    assert_eq!(names, ["isolated", "shared", "assigned", "repair"].into());
    for r in &runs {
        assert_eq!((r.missing, r.holders.len()), (0, 64));
        let sets: Vec<BTreeSet<u32>> = r.holders.iter().map(|h| h.iter().copied().collect()).collect();
        assert!(sets.iter().all(|s| s.len() == 3));
        let hosts: BTreeSet<u32> = sets.iter().flatten().copied().collect();
        assert_eq!(hosts.len(), 48);
        assert!(hosts.iter().all(|i| sets.iter().filter(|s| s.contains(i)).count() == 4));
        let survivors: BTreeSet<u32> = hosts.iter().take(16).copied().collect();
        assert!(sets.iter().all(|s| !s.is_disjoint(&survivors)));
        let (k, failures) = first_gap(&r.holders);
        assert_eq!(k, 3);
        if r.scenario == "assigned" {
            assert_eq!(failures, (0..16).map(|i| [i, i + 16, i + 32].into()).collect());
            let layout = Layout { groups: 16, copies: 3, mirrors: 0 };
            assert_eq!(layout.gap(3), Ok(Ratio::new(16, choose(48, 3).unwrap())));
        }
    }
}

#[test]
fn isolated_lan_lookups() {
    for (name, runs) in [("discovery/lan.jsonl", 5), ("round4/lan.jsonl", 1)] {
        let all = rows(name);
        assert_eq!(all.len(), 4 * runs);
        for run in all.chunks(4) {
            assert_eq!(column(&run[..3], "requests"), [256, 3, 1]);
            assert_eq!(run[..3].iter().map(|r| is(r, "received")).collect::<Vec<_>>(), [false, true, true]);
            let d = &run[3];
            assert!(!is(d, "publisher"));
            assert_eq!([n(d, "table"), n(d, "peers"), n(d, "bytes")], [1024, 256, 1 << 21]);
            assert_eq!([n(d, "setup"), n(d, "metadata"), n(d, "range_requests")], [5, 5, 6]);
        }
    }
}

#[test]
fn routed_subnets_and_seed_samples() {
    let routed = &cases("round4/routed.jsonl", "routed")[0];
    assert_eq!([n(routed, "contacts"), n(routed, "bytes"), n(routed, "seed_catalogs")], [2, 1 << 21, 0]);
    let recovery = &cases("round4/routed.jsonl", "recovery")[0];
    assert!(!is(routed, "lan") && !is(recovery, "lan") && !is(recovery, "publisher"));
    assert_eq!([n(recovery, "volunteers"), n(recovery, "bytes")], [2, 1 << 21]);
    let boot = &cases("round4/seed.jsonl", "bootstrap")[0];
    assert!(!is(boot, "lan") && !is(boot, "seed_has_catalog") && is(boot, "updated"));

    let samples = cases("round4/sample.jsonl", "sample");
    assert_eq!(column(&samples, "wait_seconds"), [1, 3, 9, 21]);
    let mut last = 0;
    for r in &samples {
        let limit = n(r, "members").min(8 * (1 + n(r, "wait_seconds") / 2));
        assert!(n(r, "observed") >= last && n(r, "observed") <= limit && !is(r, "lan"));
        last = n(r, "observed");
    }
    assert!(last > 8);
}

#[test]
fn real_groups_keep_two_copies() {
    let runs = rows("availability/groups.jsonl");
    for r in &runs[..2] {
        let held: u64 = r["chunks"].as_array().unwrap().iter().map(|c| c.as_u64().unwrap()).sum();
        assert_eq!(held, 18);
        assert!(r["domains"].as_array().unwrap().iter().all(|d| *d == r["members"]));
    }
    assert_eq!((n(&runs[2], "restored_bytes"), n(&runs[2], "survivors")), (9 << 20, 1));
}

#[test]
fn partial_rankings() {
    let split = |name: &str| -> BTreeMap<(u64, u64, String, u64), Value> {
        let key = |r: &Value| (n(r, "files"), n(r, "peers"), r["query"].to_string(), n(r, "offset"));
        cases(&format!("round4/{name}.jsonl"), "split").into_iter().map(|r| (key(&r), r)).collect()
    };
    let requests = |r: &Value| -> u64 {
        ["objects", "have", "top", "search", "group"].iter().map(|k| r[k].as_u64().unwrap_or(0)).sum()
    };
    for (before, after) in [
        ("server1-before", "server1-repeat"),
        ("server2-pair-before", "server2-pair-after"),
        ("server2-first-before", "server2-after"),
    ] {
        let (baseline, grouped) = (split(before), split(after));
        assert_eq!(baseline.len(), 12);
        assert!(baseline.keys().eq(grouped.keys()));
        for (key, r) in &grouped {
            let old = &baseline[key];
            for field in ["hits", "missing", "peer_evaluated"] {
                assert_eq!(r[field], old[field], "{after} {key:?}");
            }
            assert_eq!(n(r, "missing") + n(r, "peer_evaluated"), key.0);
            assert_eq!(n(r, "missing") == 0, key.1 == 4);
            assert!(n(r, "group") > 0 && requests(r) < requests(old));
            if key.0 == 10_000 && key.3 == 0 {
                assert!(requests(r) * 9 < requests(old));
            }
        }
    }
}

#[test]
fn later_rounds_repeat_earlier_searches() {
    let (old, new) = (cases("discovery/server2.jsonl", "loopback"), cases("round4/server2-after.jsonl", "loopback"));
    assert_eq!((old.len(), new.len()), (37, 37));
    for (a, b) in old.iter().zip(&new) {
        for key in ["query", "mode", "peers", "lost", "hits", "missing", "objects", "have", "search", "top"] {
            assert_eq!(a[key], b[key], "{key}");
        }
    }
    let observations = |name: &str| {
        let mut all = rows(&format!("round4/{name}.jsonl"));
        all.iter_mut().for_each(|r| r.as_object_mut().unwrap().retain(|k, _| !k.ends_with("ms")));
        all
    };
    let verified = observations("server2-verified");
    assert_eq!(verified.len(), 64);
    assert_eq!(verified, observations("server2-after"));
}

#[test]
fn authoring_catalogs() {
    for name in ["server1-import", "server1-repeat"] {
        let inserts = cases(&format!("round4/{name}.jsonl"), "insert");
        assert_eq!(column(&inserts, "added").iter().sum::<u64>(), 1_000_000);
        let last = inserts.last().unwrap();
        assert_eq!((n(last, "files"), n(last, "db_bytes")), (1_000_000, 486_281_216));
    }
    assert_eq!(column(&cases("round4/server1-repeat.jsonl", "removal_check"), "removed"), [1, 1000]);
}

/// The quickest group of scenarios stands for the file, which takes minutes to compute.
#[test]
fn preserve_model_is_current() {
    let name = "4 hosts";
    let suite = suites::preserve(nova_scale::SEED, Default::default(), Some(name));
    let fresh: Vec<Value> = suite.run().iter().skip(1).map(|r| serde_json::from_str(r).unwrap()).collect();
    let recorded: Vec<Value> = rows("network/preserve.jsonl").into_iter().filter(|r| r["scenario"] == name).collect();
    assert_eq!(fresh.len(), 3);
    assert!(fresh.len() == recorded.len() && fresh.iter().zip(&recorded).all(|(a, b)| close(a, b)), "{fresh:?}");
}
#[test]
fn urgent_repair_lowers_loss_on_every_network() {
    let all = cases("network/preserve.jsonl", "survival");
    let mut networks = 0;
    for group in all.chunk_by(|a, b| a["scenario"] == b["scenario"]).filter(|g| g.len() == 3) {
        let loss: Vec<f64> = group.iter().map(|r| f(r, "loss_per_year")).collect();
        let gone: Vec<f64> = group.iter().map(|r| f(r, "lost_gb")).collect();
        assert!(loss[1] < loss[0] / 4. && gone[1] < gone[0] / 4., "{group:?}");
        // With four hosts both layouts use every set of three.
        assert!(gone[2] < gone[1] || group[0]["sites"] == 4, "{group:?}");
        networks += 1;
    }
    assert_eq!(networks, 7);
}
