use crate::{
    discovery::{SyncEvent, SyncKind},
    files::{hash_bytes, FileStore, RANGE_BYTES},
    index::{self, NewFile},
    net::Server,
    protocol::{self, Link, Node},
    replication::{self, Status},
    sync::SyncEngine,
    KnownIndex, Nova, SearchMode,
};
use serde_json::json;
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::Path,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

fn timed<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    let result = f();
    (result, start.elapsed().as_secs_f64() * 1000.)
}

fn median(n: usize, mut f: impl FnMut()) -> f64 {
    let mut samples: Vec<_> = (0..n).map(|_| timed(&mut f).1).collect();
    samples.sort_by(f64::total_cmp);
    samples[n / 2]
}

fn populate(path: &Path, first: u64, last: u64, size: u64) {
    populate_batch(path, first, last, size, 5000)
}
fn populate_batch(path: &Path, first: u64, last: u64, size: u64, step: usize) {
    for start in (first..=last).step_by(step) {
        let batch: Vec<_> = (start..=last.min(start + step as u64 - 1))
            .map(|i| {
                let fields = json!({"class":format!("group{:03}", i % 100), "number": i});
                NewFile::native(
                    &format!("archive-{i:012}.bin"),
                    hash_bytes(&i.to_be_bytes()),
                    size,
                    fields.as_object().unwrap().clone(),
                )
            })
            .collect();
        index::add_files(path, &batch).unwrap();
    }
}

fn tree(store: &FileStore, root: Link, content: bool, mut visit: impl FnMut(protocol::Item)) -> serde_json::Value {
    let mut stack = vec![(String::new(), root)];
    let (mut branches, mut leaves, mut bytes, mut allocated) = (0u64, 0u64, 0u64, 0u64);
    while let Some((prefix, link)) = stack.pop() {
        let data = store.get(&link.hash().unwrap()).unwrap().unwrap();
        bytes += data.len() as u64;
        allocated += (data.len() as u64).div_ceil(4096) * 4096;
        match protocol::node(&data, &link, &prefix, content).unwrap() {
            Node::Leaf(items) => {
                leaves += 1;
                items.into_iter().for_each(&mut visit);
            }
            Node::Branch(children) => {
                branches += 1;
                for child in children {
                    stack.push((format!("{prefix}{:x}", child.digit), child.link));
                }
            }
        }
    }
    json!({"branches":branches, "leaves":leaves, "bytes":bytes, "rounded_bytes":allocated})
}

fn publish(nova: &Nova, id: &str, files: u64, ranges: u64) {
    let (v, initial_ms) = timed(|| nova.publish(id, "test", None).unwrap());
    let d = protocol::catalog(&nova.files, &v.id).unwrap().0;
    assert_eq!((d.metadata.count, d.content.count), (files, ranges));
    let count = || fs::read_dir(nova.directory().join("files")).unwrap().count();
    let initial_objects = count();
    nova.set_fields(id, 1, json!({"class":format!("changed{files}"),"number":1}).as_object().unwrap().clone()).unwrap();
    let (next, edit_ms) = timed(|| nova.publish(id, "test", None).unwrap());
    let after = protocol::catalog(&nova.files, &next.id).unwrap().0;
    assert_eq!(d.content, after.content);
    assert_ne!(d.metadata, after.metadata);
    println!(
        "SCALE {}",
        json!({"case":"publish", "files": files, "ranges":ranges, "initial_ms":initial_ms,
        "republish_ms":edit_ms, "initial_objects":initial_objects, "new_objects":count()-initial_objects,
        "metadata":tree(&nova.files, d.metadata, false, |_| {}), "content":tree(&nova.files, d.content, true, |_| {})})
    );
}

#[test]
#[ignore = "large temporary catalogs, run via scale/README.md"]
fn catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let nova = Nova::open(tmp.path()).unwrap();
    nova.generate_key("test", None).unwrap();
    let db = nova.create_index("Catalog").unwrap();
    let path = Path::new(&db.path);
    let mut previous = 0;
    for files in [1_000, 10_000, 100_000, 1_000_000] {
        let (_, add_ms) = timed(|| populate(path, previous + 1, files, RANGE_BYTES));
        println!(
            "SCALE {}",
            json!({"case":"insert", "files":files, "added":files-previous,
            "ms":add_ms, "db_bytes":fs::metadata(path).unwrap().len()})
        );
        previous = files;
        for (query, hits) in [("", 20), ("id=42", 1), ("absentword", 0), ("class:group099", 20), ("archive", 20)] {
            let ms = median(3, || {
                let page = nova.search(Some(&db.id), query, 20, 0).unwrap();
                assert!(page.complete);
                assert_eq!(
                    page.hits.len(),
                    hits.min(if query == "class:group099" { files as usize / 100 } else { 20 })
                );
            });
            println!("SCALE {}", json!({"case":"local", "files":files, "query":query, "median_ms":ms}));
        }
        if files == 1_000_000 {
            let mut conn = index::open_rw(path).unwrap();
            for removed in [1, 1000] {
                let tx = conn.transaction().unwrap();
                tx.execute("DELETE FROM publish_dirty", []).unwrap();
                tx.execute("DELETE FROM files WHERE id<=?", [removed]).unwrap();
                let (shared, ms) = timed(|| index::retained_roots(&tx).unwrap());
                assert!(shared.is_empty());
                println!("SCALE {}", json!({"case":"removal_check","files":files,"removed":removed,"ms":ms}));
                tx.rollback().unwrap();
            }
        }
        if files <= 100_000 {
            publish(&nova, &db.id, files, files);
        }
    }
}

#[test]
#[ignore = "large temporary content tree"]
fn ranges() {
    for ranges in [1024, 32_768, 524_288] {
        let tmp = tempfile::tempdir().unwrap();
        let nova = Nova::open(tmp.path()).unwrap();
        nova.generate_key("test", None).unwrap();
        let db = nova.create_index("One file").unwrap();
        populate(Path::new(&db.path), 1, 1, ranges * RANGE_BYTES);
        publish(&nova, &db.id, 1, ranges);
    }
}

#[test]
#[ignore = "many temporary databases"]
fn library() {
    let tmp = tempfile::tempdir().unwrap();
    let nova = Nova::open(tmp.path()).unwrap();
    let db = nova.create_index("Dataset").unwrap();
    populate(Path::new(&db.path), 1, 10, RANGE_BYTES);
    for i in 1..=5000 {
        if i > 1 {
            let id = format!("{:016x}", u64::from_str_radix(&db.id, 16).unwrap() ^ i as u64);
            fs::copy(&db.path, index::local_index_file(tmp.path(), &id)).unwrap();
        }
        if [1, 10, 100, 1000, 5000].contains(&i) {
            let ms = median(3, || {
                let page = nova.search(None, "id=1", 20, 0).unwrap();
                assert!(page.complete);
                assert_eq!(page.hits.len(), i.min(20));
            });
            println!("SCALE {}", json!({"case":"library", "indexes":i, "median_ms":ms}));
        }
    }
}

// Count logical requests, excluding reconnects.
static HAVE: AtomicU64 = AtomicU64::new(0);
static RECEIPT: AtomicU64 = AtomicU64::new(0);
static TOP: AtomicU64 = AtomicU64::new(0);
static GROUP: AtomicU64 = AtomicU64::new(0);
static SEARCH: AtomicU64 = AtomicU64::new(0);
pub(crate) static OBJECT: AtomicU64 = AtomicU64::new(0);

pub(crate) static BATCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn record(request: &[u8]) {
    if request[32..40] == (u64::MAX - 4).to_be_bytes() {
        BATCH.fetch_add(1, Relaxed);
        return;
    }
    let counter = match request.get(48..) {
        Some(data) if data.starts_with(b"\xa1\x66Survey") => &HAVE,
        Some(data) if data.starts_with(b"\xa1\x67Receipt") => &RECEIPT,
        Some(data) if data.starts_with(b"\xa1\x63Top") => &TOP,
        Some(data) if data.starts_with(b"\xa1\x65Group") => &GROUP,
        Some([]) => &OBJECT,
        Some(data) if data.starts_with(b"\xa1\x64Have") => &HAVE,
        Some(data) if data.starts_with(b"\xa1\x66Search") => &SEARCH,
        _ => return,
    };
    counter.fetch_add(1, Relaxed);
}

fn loopback(node: Nova) -> Server {
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    Server::listen(node.files, true, socket).unwrap()
}

#[test]
#[ignore = "loopback traffic and temporary profiles, run alone"]
fn network() {
    for files in [1_000, 10_000] {
        let tmp = tempfile::tempdir().unwrap();
        let publisher = Nova::open(tmp.path().join("publisher")).unwrap();
        publisher.generate_key("test", None).unwrap();
        let db = publisher.create_index("Search").unwrap();
        populate(Path::new(&db.path), 1, files, RANGE_BYTES);
        let v = publisher.publish(&db.id, "test", None).unwrap();
        let root = protocol::catalog(&publisher.files, &v.id).unwrap().0.metadata;
        let mut manifests = Vec::new();
        let shape = tree(&publisher.files, root, false, |item| manifests.push(item.object().unwrap()));
        let leaves = shape["leaves"].as_u64().unwrap();
        let nodes = leaves + shape["branches"].as_u64().unwrap();
        let mut servers = vec![loopback(Nova::open(publisher.directory()).unwrap())];
        let mut client = Nova::open(tmp.path().join("light")).unwrap();
        for (peers, lost) in [(1, false), (8, false), (32, false), (128, false), (256, false), (8, true)] {
            if files > 1000 && lost {
                continue;
            }
            while servers.len() < peers {
                servers.push(loopback(Nova::open(tmp.path().join(servers.len().to_string())).unwrap()));
            }
            client.set_peers(
                servers.iter().take(peers).map(|s| SocketAddr::from((Ipv4Addr::LOCALHOST, s.port))).collect(),
            );
            if peers == 1 {
                client.fetch_light(&v.id, Some(&v.signer)).unwrap();
            }

            if lost {
                for key in &manifests {
                    fs::remove_file(publisher.directory().join("files").join(key)).unwrap();
                }
            } else {
                OBJECT.store(0, Relaxed);
                let ms = median(3, || {
                    let hit = client.file(&v.id, 42).unwrap();
                    assert_eq!(hit.file.id, 42);
                });
                let objects = OBJECT.load(Relaxed) / 3;
                assert!(objects <= protocol::MAX_DEPTH as u64 + 2);
                println!(
                    "SCALE {}",
                    json!({"case":"file", "files":files, "peers":peers,
                    "objects":objects, "median_ms":ms})
                );
            }
            let run = |query: &str, mode| {
                for c in [&TOP, &HAVE, &SEARCH, &OBJECT, &replication::RECEIVED] {
                    c.store(0, Relaxed);
                }
                let (page, ms) = timed(|| client.search_mode(Some(&v.id), query, 20, 0, mode).unwrap());
                let cov = &page.coverage[0];
                let top = TOP.load(Relaxed);
                let have = HAVE.load(Relaxed);
                let search = SEARCH.load(Relaxed);
                let objects = OBJECT.load(Relaxed);
                println!(
                    "SCALE {}",
                    json!({"case":"loopback","files":files,"peers":peers,"query":query,
                    "mode":format!("{mode:?}"),"lost":lost,"ms":ms,"top":top,"have":have,"search":search,"objects":objects,
                    "nodes":nodes,"leaves":leaves,"hits":page.hits.len(),"missing":cov.missing,
                    "peer_evaluated":cov.peer_evaluated,"object_reply_bytes":replication::RECEIVED.load(Relaxed)})
                );
                assert_eq!(cov.total, files);
                assert_eq!(cov.evaluated + cov.peer_evaluated + cov.missing, files);
                let exact = query.starts_with("id=");
                assert_eq!(
                    cov.missing,
                    if lost && query == "id=42" {
                        1
                    } else if lost && !exact {
                        files
                    } else {
                        0
                    }
                );
                assert_eq!(
                    page.hits.len(),
                    match query {
                        "id=42" if !lost => 1,
                        "archive" if !lost => 20,
                        _ => 0,
                    }
                );
                if exact {
                    assert_eq!(top + have + search, 0);
                    assert_eq!(cov.peer_evaluated, 0);
                    assert_eq!(page.complete, cov.missing == 0);
                    assert!(objects <= protocol::MAX_DEPTH as u64 + 1 + peers as u64);
                } else if mode == SearchMode::Distributed {
                    assert_eq!(have, if lost { 1 + leaves * peers.min(8) as u64 } else { 1 });
                    assert_eq!(top, u64::from(!lost));
                    assert_eq!(search, 0);
                    assert!(!page.complete);
                    if lost {
                        assert_eq!(objects, nodes + 2 * files)
                    }
                } else {
                    assert_eq!(top + have + search, 0);
                    assert!(page.complete);
                }
            };
            run("id=42", SearchMode::Distributed);
            run("id=999999", SearchMode::Distributed);
            run("absentword", SearchMode::Distributed);
            if peers == 8 && !lost {
                run("archive", SearchMode::Distributed);
                run("id=42", SearchMode::Verify);
            }
        }
    }
}

fn subscriptions(nova: &Nova, count: usize) {
    let known: Vec<_> = (1..=count)
        .map(|i| KnownIndex {
            light: true,
            index_id: format!("{i:064x}"),
            signer: "3".repeat(64),
            seq: 0,
            version: format!("{i:064x}"),
            name: format!("Dataset {i}"),
            updated_at: 1,
        })
        .collect();
    fs::write(nova.directory().join("known_indexes.json"), serde_json::to_vec(&known).unwrap()).unwrap();
}

#[test]
#[ignore = "gossip handler microbenchmark"]
fn gossip() {
    let tmp = tempfile::tempdir().unwrap();
    let nova = Nova::open(tmp.path()).unwrap();
    let engine = SyncEngine::new(tmp.path().into(), nova.files.clone(), Box::new(|_| {}));
    let from = SocketAddr::from((Ipv4Addr::LOCALHOST, 1234));
    let message = SyncEvent {
        kind: SyncKind::Want,
        peer_id: "1".repeat(64),
        from,
        block_addr: from.into(),
        topic: "a".repeat(64),
        seq: 0,
        head: "b".repeat(64),
    };
    for followed in [1, 10, 100, 1000, 10_000, 100_000] {
        subscriptions(&nova, followed);
        assert_eq!(engine.wants().len(), followed);
        let announcements = engine.announcements(false).len();
        assert_eq!(announcements, followed.min(8));
        for _ in 0..(followed.div_ceil(4) + 3) {
            assert!(engine.announcements(false).len() <= 8);
        }
        let steady: usize = (0..60).map(|_| engine.announcements(false).len()).sum();
        assert_eq!(steady, followed.min(480));
        let loops = 10000;
        let ms = median(9, || {
            for _ in 0..loops {
                engine.handle(message.clone());
            }
        }) / loops as f64;
        println!(
            "SCALE {}",
            json!({"case":"gossip","followed":followed,"announcements":announcements,"steady_60_ticks":steady,"unknown_want_median_ms":ms})
        );
    }
}

#[test]
#[ignore = "temporary replica accounting fixture"]
fn recount() {
    for datasets in [1, 10, 100, 1000] {
        let tmp = tempfile::tempdir().unwrap();
        let nova = Nova::open(tmp.path()).unwrap();
        for i in 1..=datasets {
            let id = format!("{i:064x}");
            let dir = tmp.path().join("replicas").join(&id);
            fs::create_dir_all(&dir).unwrap();
            let status = Status { index_id: id, ..Default::default() };
            fs::write(dir.join("policy.json"), serde_json::to_vec(&status).unwrap()).unwrap();
            for j in 0..10_000 / datasets {
                fs::write(dir.join(format!("{i:032x}{j:032x}")), [1]).unwrap();
            }
        }
        let snapshot_ms = median(3, || {
            assert_eq!(nova.replication_snapshot().unwrap().datasets.len(), datasets);
        });
        let recount_ms = median(3, || {
            let report = nova.replication_status().unwrap();
            assert_eq!(report.datasets.len(), datasets);
            assert!(report.used >= 10_000 * 4096);
        });
        println!(
            "SCALE {}",
            json!({"case":"recount","datasets":datasets,"objects":10000,
            "snapshot_ms":snapshot_ms, "recount_ms":recount_ms})
        );
    }
}

fn shape(keys: &[u64], depth: usize) -> (usize, usize) {
    if depth > 0 && keys.len() <= protocol::LEAF {
        return (0, 1);
    }
    assert!(depth < 16);
    let digit = |k: u64| (k >> (60 - 4 * depth)) & 15;
    let (mut branches, mut leaves) = (1, 0);
    for part in keys.chunk_by(|a, b| digit(*a) == digit(*b)) {
        let (b, l) = shape(part, depth + 1);
        branches += b;
        leaves += l;
    }
    (branches, leaves)
}

#[test]
#[ignore = "fifty million file keys"]
fn occupancy() {
    let mut keys = Vec::with_capacity(50_000_000);
    for files in [1000, 10_000, 32_768, 100_000, 524_288, 1_000_000, 8_388_608, 10_000_000, 50_000_000] {
        for i in keys.len() + 1..=files {
            keys.push(u64::from_str_radix(&protocol::file_key(i as u64)[..16], 16).unwrap());
        }
        keys.sort_unstable();
        let (branches, leaves) = shape(&keys, 0);
        println!("SCALE {}", json!({"case":"occupancy","files":files,"branches":branches,"leaves":leaves}));
    }
}

#[test]
#[ignore = "loopback replication, run alone"]
fn preservation() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let publisher = Nova::open(tmp.path().join("publisher")).unwrap();
    publisher.generate_key("test", None).unwrap();
    let db = publisher.create_index("Preservation").unwrap();
    let input = tmp.path().join("data");
    {
        let mut f = fs::File::create(&input).unwrap();
        for i in 0..64 {
            f.write_all(&vec![i; RANGE_BYTES as usize]).unwrap();
        }
    }
    publisher.add_files(&db.id, &[input], &Default::default()).unwrap();
    let root = crate::parse_hash(publisher.file(&db.id, 1).unwrap().file.root.as_ref().unwrap()).unwrap();
    let v = publisher.publish(&db.id, "test", None).unwrap();

    let addr = |s: &Server| SocketAddr::from((Ipv4Addr::LOCALHOST, s.port));
    let keys: Vec<_> = (0..64).map(|i| protocol::range_key(&root, i * RANGE_BYTES)).collect();
    for scenario in ["isolated", "shared", "assigned", "repair"] {
        let mut source = loopback(Nova::open(publisher.directory()).unwrap());
        let profiles = tempfile::tempdir_in(tmp.path()).unwrap();
        let mut volunteers = vec![];
        // Replica counts alone do not capture correlated loss.
        let mut holders = vec![Vec::new(); 64];
        let mut retained = 0;
        HAVE.store(0, Relaxed);
        RECEIPT.store(0, Relaxed);
        let repair = scenario == "repair";
        let mut lost_ranges = 0;
        for i in 0..48 + usize::from(repair) {
            if repair && i == 16 {
                assert!(holders.iter().all(|h| h.len() == 1));
                drop(volunteers.remove(0));
                drop(source);
                source = loopback(Nova::open(publisher.directory()).unwrap());
                retained = 0;
                holders.iter_mut().for_each(Vec::clear);
                for j in 1..16 {
                    let mut n = Nova::open(profiles.path().join(j.to_string())).unwrap();
                    n.set_peers(vec![addr(&source)]);
                    let policy = n.replication_snapshot().unwrap().datasets.remove(0).policy;
                    let status = n.replicate(&v.id, policy).unwrap();
                    assert_eq!((status.failed, status.chunks_held), (0, 4));
                    retained += status.used;
                    for (key, hosts) in keys.iter().zip(&mut holders) {
                        if replication::has(n.directory(), &format!("r{key}")) {
                            hosts.push(j);
                        }
                    }
                }
                lost_ranges = holders.iter().filter(|h| h.is_empty()).count();
                assert_eq!(lost_ranges, 4);
            }
            let mut volunteer = Nova::open(profiles.path().join(i.to_string())).unwrap();
            // The fixed budget must fit four full ranges. The repeated test bytes otherwise
            // compress enough for a single volunteer to hold the entire dataset.
            volunteer.set_compression(false).unwrap();
            let mut peers = vec![addr(&source)];
            if scenario == "shared" {
                peers.extend(volunteers.iter().map(addr));
            }
            volunteer.set_peers(peers);
            volunteer.fetch_light(&v.id, Some(&v.signer)).unwrap();
            let mut policy =
                replication::Policy { metadata: false, budget: Some(4 * RANGE_BYTES + 131072), ..Default::default() };
            if scenario == "assigned" {
                policy.prefixes = keys[i % 16 * 4..i % 16 * 4 + 4].iter().map(|key| key[..32].to_string()).collect();
            }
            let status = volunteer.replicate(&v.id, policy).unwrap();
            assert_eq!((status.failed, status.chunks_held), (0, 4));
            for (key, hosts) in keys.iter().zip(&mut holders) {
                if replication::has(volunteer.directory(), &format!("r{key}")) {
                    hosts.push(i);
                }
            }
            if repair && i == 16 {
                assert!(holders.iter().all(|h| h.len() == 1));
            }
            retained += status.used;
            volunteers.push(loopback(volunteer));
        }
        let copies: Vec<_> = holders.iter().map(Vec::len).collect();
        assert_eq!(copies.iter().sum::<usize>(), 192);
        assert_eq!(copies, [3; 64]);
        let mut reader = Nova::open(profiles.path().join("reader")).unwrap();
        reader.set_peers(volunteers.iter().map(addr).collect());
        let mut fetch = reader.fetcher();
        OBJECT.store(0, Relaxed);
        let mut missing = 0;
        for (i, count) in copies.iter().enumerate() {
            match fetch.chunk(&root, 64 * RANGE_BYTES, i as u64 * RANGE_BYTES) {
                Ok((_, data)) => {
                    assert!(*count > 0);
                    assert_eq!(data.len(), RANGE_BYTES as usize);
                    assert!(data.iter().all(|&b| b == i as u8));
                }
                Err(_) => {
                    assert_eq!(*count, 0);
                    missing += 1;
                }
            }
        }
        println!(
            "SCALE {}",
            json!({"case":"preservation", "scenario":scenario, "volunteers":48,
            "ranges":64,"copies":copies,"holders":holders,"missing":missing,"below_three":copies.iter().filter(|&&n|n<3).count(),
            "lost_before_repair":lost_ranges,"receipts":RECEIPT.load(Relaxed),"have":HAVE.load(Relaxed),"range_requests":OBJECT.load(Relaxed),"charged_bytes":retained})
        );
    }
}

#[test]
#[ignore = "1024 loopback servers, set ulimit -n 8192"]
fn late_source() {
    let tmp = tempfile::tempdir().unwrap();
    let publisher = Nova::open(tmp.path().join("publisher")).unwrap();
    publisher.generate_key("test", None).unwrap();
    let db = publisher.create_index("Rare").unwrap();
    populate(Path::new(&db.path), 1, 10_000, RANGE_BYTES);
    let v = publisher.publish(&db.id, "test", None).unwrap();
    let source = loopback(publisher);
    let addr = |s: &Server| SocketAddr::from((Ipv4Addr::LOCALHOST, s.port));
    let mut client = Nova::open(tmp.path().join("client")).unwrap();
    client.set_peers(vec![addr(&source)]);
    client.fetch_light(&v.id, Some(&v.signer)).unwrap();
    let mut client = Nova::open(client.directory()).unwrap();
    let engine = SyncEngine::new(client.directory().into(), client.files.clone(), Box::new(|_| {}));
    let others: Vec<_> = (0..1023).map(|i| loopback(Nova::open(tmp.path().join(i.to_string())).unwrap())).collect();
    let mut peers: Vec<_> = others.iter().map(addr).collect();
    peers.push(addr(&source));
    let announced = |from: SocketAddr| {
        engine.handle(SyncEvent {
            kind: SyncKind::Want,
            peer_id: "1".repeat(64),
            from,
            block_addr: from.into(),
            topic: crate::sync::topic(&v.index_id),
            seq: 0,
            head: crate::sync::seal_head(&v.index_id, 0, &v.id),
        })
    };
    for (scenario, expected) in [("cold", 1027), ("learned", 4), ("announced", 4), ("stale", 5)] {
        if scenario == "announced" {
            client.files.routes.clear_hints();
            announced(addr(&source));
        }
        if scenario == "stale" {
            let retired = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            peers[0] = retired.local_addr().unwrap();
            announced(peers[0]);
            drop(retired);
        }
        client.set_peers(peers.clone());
        for c in [&TOP, &HAVE, &SEARCH, &OBJECT] {
            c.store(0, Relaxed)
        }
        let (page, ms) =
            timed(|| client.search_mode(Some(&v.id), "id=42 class:group042", 20, 0, SearchMode::Distributed).unwrap());
        let objects = OBJECT.load(Relaxed);
        println!(
            "SCALE {}",
            json!({"case":"late_source","scenario":scenario,"peers":peers.len(),"files":10000,
            "objects":objects,"have":HAVE.load(Relaxed),"search":SEARCH.load(Relaxed),"ms":ms})
        );
        assert_eq!(objects, expected);
        assert_eq!(HAVE.load(Relaxed) + SEARCH.load(Relaxed), 0);
        assert!(page.complete);
        assert_eq!(page.hits.len(), 1);
        assert_eq!(page.hits[0].file.id, 42);
    }
    for (q, offset) in [("id=42 class:wrong", 0), ("id=42", 1)] {
        let page = client.search_mode(Some(&v.id), q, 20, offset, SearchMode::Distributed).unwrap();
        assert!(page.complete && page.hits.is_empty());
    }
    announced(peers[0]);
    for c in [&TOP, &HAVE, &SEARCH, &OBJECT] {
        c.store(0, Relaxed)
    }
    let (page, ms) = timed(|| client.search_mode(Some(&v.id), "absentword", 20, 0, SearchMode::Distributed).unwrap());
    assert_eq!(page.coverage[0].missing, 0);
    assert_eq!(OBJECT.load(Relaxed), 4);
    assert_eq!(HAVE.load(Relaxed), 1);
    assert_eq!(TOP.load(Relaxed), 1);
    assert_eq!(SEARCH.load(Relaxed), 0);
    println!(
        "SCALE {}",
        json!({"case":"late_source","scenario":"stale_broad","top":TOP.load(Relaxed),"peers":peers.len(),"files":10000,
        "objects":OBJECT.load(Relaxed),"have":HAVE.load(Relaxed),"search":SEARCH.load(Relaxed),"ms":ms})
    );
}

#[test]
fn ranking_tracks_signed_versions_and_hides_unpublished_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let publisher = Nova::open(tmp.path().join("publisher")).unwrap();
    publisher.generate_key("test", None).unwrap();
    let db = publisher.create_index("Rank").unwrap();
    populate(Path::new(&db.path), 1, 600, RANGE_BYTES);
    let v = publisher.publish(&db.id, "test", None).unwrap();
    let source = loopback(Nova::open(publisher.directory()).unwrap());
    let mut client = Nova::open(tmp.path().join("reader")).unwrap();
    client.set_peers(vec![(Ipv4Addr::LOCALHOST, source.port).into()]);
    client.fetch_light(&v.id, Some(&v.signer)).unwrap();
    let check = |q: &str, offset| {
        let page = client.search_mode(Some(&v.id), q, 7, offset, SearchMode::Distributed).unwrap();
        assert!(!page.complete);
        assert_eq!(page.coverage[0].missing, 0);
        assert_eq!(page.coverage[0].peer_evaluated, 600);
        (page.hits.iter().map(|h| h.file.id).collect::<Vec<_>>(), page.more)
    };
    for (q, offset) in [("archive sort:id-desc", 4), ("class:group001", 0), ("absent", 0), ("archive", 127)] {
        let expected = publisher.search(Some(&db.id), q, 7, offset).unwrap();
        assert_eq!(check(q, offset), (expected.hits.iter().map(|h| h.file.id).collect::<Vec<_>>(), expected.more));
    }
    publisher.set_fields(&db.id, 1, json!({"class":"draftonly"}).as_object().unwrap().clone()).unwrap();
    assert_eq!(check("class:group001", 0).0, vec![1, 101, 201, 301, 401, 501]);
    assert!(check("draftonly", 0).0.is_empty());
    publisher.publish(&db.id, "test", None).unwrap();
    let old = client.search_mode(Some(&v.id), "class:group001", 7, 0, SearchMode::Distributed).unwrap();
    assert_eq!(old.hits.len(), 6);
    assert_eq!(old.coverage[0].missing, 0);
}

#[test]
#[ignore = "transaction-size experiment on disposable authoring catalogs"]
fn import_batches() {
    let total = 150_000;
    for batch in [5_000, 50_000] {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("bulk.sqlite");
        index::create(&db, "Bulk").unwrap();
        let (_, ms) = timed(|| populate_batch(&db, 1, total, RANGE_BYTES, batch));
        let c = index::open_ro(&db).unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM files", [], |r| r.get(0)).unwrap();
        assert_eq!(n as u64, total);
        println!(
            "SCALE {}",
            json!({"case":"import_batch","files":total,"batch":batch,"ms":ms,
            "transactions":total/(batch as u64),"bytes":fs::metadata(&db).unwrap().len()})
        );
    }
}

#[test]
#[ignore = "publisher offline, four temporary metadata volunteers, run alone"]
fn split_catalog() {
    for files in [1000, 10_000] {
        let tmp = tempfile::tempdir().unwrap();
        let publisher = Nova::open(tmp.path().join("publisher")).unwrap();
        publisher.generate_key("pub", None).unwrap();
        let db = publisher.create_index("Split").unwrap();
        populate(Path::new(&db.path), 1, files, RANGE_BYTES);
        let v = publisher.publish(&db.id, "pub", None).unwrap();
        let server = publisher.serve_direct().unwrap();
        let join = |name: &str| {
            let mut n = Nova::open(tmp.path().join(name)).unwrap();
            n.set_peers(vec![(Ipv4Addr::LOCALHOST, server.port).into()]);
            n.fetch_light(&v.id, Some(&v.signer)).unwrap();
            n
        };
        let mut client = join("light");
        let mut hosts = vec![];
        let mut held = vec![];
        for i in 0..4 {
            let peer = join(&format!("host{i}"));
            let prefixes = (i * 4..i * 4 + 4).map(|d| format!("{d:x}")).collect();
            let status =
                peer.replicate(&v.id, replication::Policy { content: false, prefixes, ..Default::default() }).unwrap();
            held.push(status.metadata_held);
            hosts.push(loopback(peer));
        }
        assert_eq!(held.iter().sum::<u64>(), files);
        drop(server);
        for n in [4, 3] {
            client.set_peers(hosts[..n].iter().map(|s| (Ipv4Addr::LOCALHOST, s.port).into()).collect());
            for (q, offset) in [("absentword", 0), ("archive", 0), ("class:group042 sort:id-desc", 3)] {
                let expected = publisher.search(Some(&db.id), q, 20, offset).unwrap();
                for c in [&GROUP, &HAVE, &TOP, &SEARCH, &OBJECT, &replication::RECEIVED] {
                    c.store(0, Relaxed)
                }
                let (page, ms) =
                    timed(|| client.search_mode(Some(&v.id), q, 20, offset, SearchMode::Distributed).unwrap());
                let cov = &page.coverage[0];
                let ids = |p: &crate::SearchPage| p.hits.iter().map(|h| h.file.id).collect::<Vec<_>>();
                println!(
                    "SCALE {}",
                    json!({"case":"split","files":files,"peers":n,"query":q,"ms":ms,
                    "offset":offset,"hits":ids(&page),"missing":cov.missing,"peer_evaluated":cov.peer_evaluated,
                    "objects":OBJECT.load(Relaxed),"have":HAVE.load(Relaxed),"search":SEARCH.load(Relaxed),
                    "group":GROUP.load(Relaxed),"top":TOP.load(Relaxed),"object_reply_bytes":replication::RECEIVED.load(Relaxed)})
                );
                assert!(!page.complete);
                assert_eq!(cov.missing, held[n..].iter().sum::<u64>());
                assert_eq!(cov.peer_evaluated + cov.evaluated + cov.missing, files);
                if n == 4 {
                    assert_eq!((ids(&page), page.more), (ids(&expected), expected.more));
                }
            }
        }
    }
}
