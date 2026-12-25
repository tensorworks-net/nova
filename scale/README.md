# Nova scale tests

[Recorded results](results/) include local benchmarks, network tests, and
simulations. The fixtures span multiple versions of Nova. Use request counts
and coverage for comparisons across hosts. Simulated capacity is a model
estimate.

The models are in the `nova-scale` crate. They read their limits from
`nova-core`, and the tests check them against exact results, sampling, and the
recorded measurements.

```sh
cargo test --locked -p nova-scale
```

After a change to a model or a limit, record its results again. The tests fail
until the recorded file matches.

```sh
cargo build --release --locked -p nova-scale -p tensorworks-nova-cli
target/release/nova-scale baseline > scale/results/model.jsonl
target/release/nova-scale after > scale/results/after/model.jsonl
target/release/nova-scale discovery > scale/results/discovery/model.jsonl
target/release/nova-scale availability > scale/results/availability/model.jsonl
target/release/nova-scale network > scale/results/network/model.jsonl
target/release/nova-scale preserve > scale/results/network/preserve.jsonl
```

`preserve` takes about two minutes on 12 cores. Use `--only "repair at once"`
for one scenario and `--runs`, `--years` and `--forks` to trade time for precision.

`nova-scale trace` prints one run of the models event by event, for drawing.

Three experiments run real `nova-cli` processes. Run them where no other Nova
peer can answer. The routed test makes its own network namespaces and requires
Linux and iproute2.
Where unprivileged namespaces are disabled, use `sudo unshare -n` instead of
`unshare -Urn`.

```sh
unshare -Urn sh -c 'ip link set lo up; target/release/nova-scale groups'
unshare -Urn sh -c 'ip link set lo up; target/release/nova-scale seed-sample'
bash scale/routed.sh
```

`repair.sh` times how soon a group replaces the copies of a member that fails or
leaves while the others verify what they hold. It limits memory and disk speed
in a container, and takes 5 to 10 minutes.

```sh
bash scale/repair.sh now target/release/nova-scale target/release/nova-cli
BUILD=now bash scale/repair.sh leave target/release/nova-scale target/release/nova-cli --leave
```

## The network lab

`lab.sh` runs real `nova-cli` processes in networks that misbehave: lossy,
slow, uneven and crowded lines, partitions, crashes, wrong clocks, full disks,
firewalls, NAT, hostile hosts, dead swarms and news servers that hang up. Each
[scenario](src/scenarios.rs) has network, mount and process namespaces of its
own, so several run side by side without touching the network of the computer,
and nothing keeps running after an interruption. It downloads real files and
compares every byte.

```sh
cargo build --release --locked -p nova-scale -p tensorworks-nova-cli
sudo bash scale/lab.sh -j 8 > scale/results/lab/lab.jsonl   # all, about 8 minutes
sudo bash scale/lab.sh partition usenet_drops               # some
target/release/nova-scale lab                               # names
```

It requires Linux, root, iproute2, nftables and ethtool. The torrent scenarios
use aria2 and the ones about clocks use faketime. Use one job per core at most, since
a busy processor changes the times.

Each result is one line of JSON with `ok` and either measurements or an error.
`plain_seconds` is how long a single TCP connection took for as many bytes on
the same line, or `null` if it needed more than 100 seconds. Download times
include the three seconds in which `nova-cli` looks for peers. Times on lossy
lines vary by a factor of two or more between runs.

`loss_25`, which drops a quarter of the packets in each direction, is at the
limit of what Nova can use. It failed in three of eight runs.

Run the optional benchmarks individually or as a suite. The largest cases
create temporary catalogs with a million rows or open 1,024 listeners.

```sh
ulimit -n 8192
cargo test --release --locked -p tensorworks-nova --lib scale:: -- --ignored --nocapture --test-threads=1
```

| Workload | Model or test | Results |
| --- | --- | --- |
| Catalog size and search | [Tree](src/tree.rs), [search](src/search.rs), [storage](src/storage.rs) | [Baseline](results/model.jsonl), [updates](results/after/) |
| Peer discovery and routing | [Peer table](src/table.rs), [lookup](src/lookup.rs), [announcements](src/announce.rs), [real nodes](src/nodes.rs) | [LAN](results/discovery/), [routed](results/round4/) |
| Version propagation | [Gossip](src/gossip.rs) | [Network](results/network/) |
| Placement and repair | [Placement](src/placement.rs), [groups](src/groups.rs), [loss over time](src/durability.rs), [private groups over years](src/preserve.rs) | [Network](results/network/), [updates](results/after/) |
| Outages | [Availability](src/availability.rs) | [Availability](results/availability/) |
| Networks that misbehave | [Lab](src/lab.rs), [scenarios](src/scenarios.rs), [bridges](src/bridges.rs) | [Lab](results/lab/) |
| Peer count estimates | [Population](../crates/nova-core/src/discovery/population.rs) | [Population](results/population.jsonl) |
