//! One run of each model in enough detail to draw it.
use crate::{
    gossip, groups,
    preserve::{self, BEFORE, SHIPPED},
    suites::stream,
    table,
};
use nova_core::model::place;
use serde_json::{json, Value};

pub fn trace(seed: u64) -> Value {
    let lan = table::Lan { unreachable: 0.1, ..Default::default() };
    let table = table::simulate(&mut stream(seed, "trace table"), lan);

    // Slow transfers, so that the publisher leaves while most followers still wait.
    let spread = gossip::Spread { pull_ms: 1000., publisher_leaves: Some(1.), ..Default::default() };
    let spread = gossip::simulate(&mut stream(seed, "trace gossip"), spread);

    let mut rng = stream(seed, "trace group");
    let domains = groups::members(&mut rng, &[4; 6]);
    let ids: Vec<u64> = domains.iter().flatten().copied().collect();
    let keys: Vec<u64> = (0..96).map(|_| rng.next_u64()).collect();
    let find = |id: &u64| ids.iter().position(|i| i == id).unwrap();
    // One plan for each set of domains online, as the failures follow one another.
    let failures = [1, 2];
    let plans: Vec<Vec<Vec<usize>>> = (0..=failures.len())
        .map(|gone| {
            let online = domains.iter().enumerate().filter(|(d, _)| !failures[..gone].contains(d));
            let online: Vec<Vec<u64>> = online.map(|(_, ids)| ids.clone()).collect();
            keys.iter().map(|k| place(&online, 3, *k).iter().map(find).collect()).collect()
        })
        .collect();

    // Two hosts with parts in common lost within minutes, met by the old rules and by those that ship
    let net = preserve::Network { parts: 96, ..Default::default() };
    let story_seed = stream(seed, "trace repair").next_u64();
    let leaving = preserve::departure(net, SHIPPED, story_seed, 5);
    let shared = leaving.start.iter().find(|p| p.contains(&5)).expect("every host holds something");
    let second = usize::from(*shared.iter().find(|h| **h != 5).unwrap());
    let lost = [(5, 0.), (second, 0.25)];
    let repair = [BEFORE, SHIPPED].map(|rules| preserve::losses(net, rules, story_seed, &lost));

    json!({
        "seed": seed,
        "table": {"summary": table, "places": table.places},
        "gossip": {"summary": spread, "updates": spread.updates},
        "group": {
            "domains": domains.iter().map(Vec::len).collect::<Vec<_>>(),
            "target": 3,
            "failures": failures,
            "plans": plans,
        },
        "repair": repair,
        "leaving": leaving,
        "network": net,
    })
}
