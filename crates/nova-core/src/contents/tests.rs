use super::*;
use crate::{IndexKeys, Published, Secret};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;

fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn body(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 31 + i / 253 + i / 70_001) % 251) as u8).collect()
}

fn publisher(root: &Path, keys: &IndexKeys, files: &[(&str, Vec<u8>)]) -> (Nova, String, Published) {
    let node = Nova::open(root.join("owner")).unwrap();
    node.generate_key("K", None).unwrap();
    let id = node.create_private_index("Files", keys).unwrap().id;
    let folder = root.join("Folder");
    std::fs::create_dir_all(&folder).unwrap();
    for (name, bytes) in files {
        std::fs::write(folder.join(name), bytes).unwrap();
    }
    node.add_files(&id, &[folder], &Default::default()).unwrap();
    let version = node.publish(&id, "K", None).unwrap();
    (node, id, version)
}

fn reader(root: &Path, name: &str, port: u16, version: &str, signer: &str) -> Nova {
    let mut node = Nova::open(root.join(name)).unwrap();
    node.set_peers(vec![local(port)]);
    node.fetch(version, Some(signer), |_, _| {}).unwrap();
    node
}

fn only(node: &Nova, name: &str) -> (Hit, FolderFile) {
    let hit = node.search(None, "", 10, 0).unwrap().hits.remove(0);
    let member = node.folder_files(&hit).unwrap().into_iter().find(|f| f.path == name).unwrap();
    (hit, member)
}

#[test]
fn parts_of_a_file_arrive_without_the_rest() {
    let tmp = tempfile::tempdir().unwrap();
    let big = body(9 * 1024 * 1024 + 12_345);
    let (owner, _, v) = publisher(tmp.path(), &IndexKeys::default(), &[("big", big.clone()), ("empty", vec![])]);
    let server = owner.serve_direct().unwrap();
    let node = reader(tmp.path(), "reader", server.port, &v.id, &v.signer);
    let (hit, member) = only(&node, "big");
    let file = node.contents(&hit, Some(&member)).unwrap();
    assert_eq!((file.size(), file.loaded()), (big.len() as u64, 0));
    // The header, and the last page, as a database asks for them.
    assert_eq!(file.read(0, 100).unwrap(), big[..100]);
    assert_eq!(file.read(0, 4096).unwrap(), big[..4096]);
    assert_eq!(file.loaded(), PART);
    assert_eq!(file.read(big.len() as u64 - 50, 4096).unwrap(), big[big.len() - 50..]);
    assert_eq!(file.loaded(), PART + (big.len() as u64) % PART);
    // Parts that overlap with what is there, at odd borders.
    let (start, end) = (PART as usize - 7, 3 * 1024 * 1024 + 11);
    let before = file.loaded();
    assert_eq!(file.read(start as u64, (end - start) as u64).unwrap(), big[start..end]);
    assert_eq!(file.read_arrived(start as u64, 100).unwrap(), big[start..start + 100]);
    assert!(file.loaded() > before + 2 * 1024 * 1024 && file.loaded() < big.len() as u64, "{}", file.loaded());
    assert_eq!(file.read(big.len() as u64, 10).unwrap(), b"");
    assert_eq!(file.read(u64::MAX, u64::MAX).unwrap(), b"");
    assert!(node.contents(&hit, None).is_err(), "a folder has no contents of its own");
    let empty = node.contents(&hit, Some(&only(&node, "empty").1)).unwrap();
    assert_eq!((empty.size(), empty.read(0, 10).unwrap()), (0, vec![]));
    // Nothing of it counts as downloaded.
    assert!(!node.of(&hit.index_id).files.has(&parse_hash(&member.root().unwrap()).unwrap()));

    // The publisher reads its own file, and does not copy it.
    let (hit, member) = only(&owner, "big");
    let own = owner.contents(&hit, Some(&member)).unwrap();
    assert_eq!(own.loaded(), own.size());
    assert_eq!(own.read(1_048_570, 2_000_000).unwrap(), big[1_048_570..3_048_570]);
    assert!(own.0.board.lock().unwrap().kept.file.is_none());
}

#[test]
fn reads_in_a_row_run_ahead_and_fetch_nothing_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let big = body(12 * 1024 * 1024 + 99);
    let (owner, _, v) = publisher(tmp.path(), &IndexKeys::default(), &[("big", big.clone())]);
    let server = owner.serve_direct().unwrap();
    let node = reader(tmp.path(), "reader", server.port, &v.id, &v.signer);
    let (hit, member) = only(&node, "big");
    let file = Arc::new(node.contents(&hit, Some(&member)).unwrap());
    let step = 1024 * 1024;
    for i in 0..3 {
        assert_eq!(file.read((i * step) as u64, step as u64).unwrap(), big[i * step..(i + 1) * step]);
    }
    let until = Instant::now() + Duration::from_secs(20);
    while file.loaded() < 6 * step as u64 {
        assert!(Instant::now() < until, "nothing was read ahead: {}", file.loaded());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(file.loaded() <= 9 * step as u64, "{}", file.loaded());
    // Many readers at once.
    std::thread::scope(|scope| {
        for lane in 0..8 {
            let (file, big) = (&file, &big);
            scope.spawn(move || {
                for i in 0..40 {
                    let start = (i * 7919 * (lane + 3) * 41) % big.len();
                    let end = big.len().min(start + 90_000);
                    assert_eq!(file.read(start as u64, 90_000).unwrap(), big[start..end]);
                }
            });
        }
    });
    assert_eq!(file.read(0, MAX_READ).unwrap(), big);
    // What is kept is no longer than the file, so no byte was kept twice.
    assert_eq!(file.loaded(), big.len() as u64);
}

#[test]
fn encrypted_files_are_read_from_any_place_and_kept_encrypted() {
    let tmp = tempfile::tempdir().unwrap();
    let keys = IndexKeys { peering: Some(Secret::generate()), encryption: Some(Secret::generate()) };
    let big = body(2 * 1024 * 1024 + 500);
    let (owner, id, v) = publisher(tmp.path(), &keys, &[("big", big.clone())]);
    let server = owner.serve_direct().unwrap();
    let node = reader(tmp.path(), "reader", server.port, &owner.invite(&id, true).unwrap(), &v.signer);
    let (hit, member) = only(&node, "big");
    let file = node.contents(&hit, Some(&member)).unwrap();
    for (start, len) in [(1_048_576 - 3, 9), (0, 70), (1_500_001, 300_000), (2_097_152, 5000)] {
        let end = big.len().min(start + len);
        assert_eq!(file.read(start as u64, len as u64).unwrap(), big[start..end], "{start}");
    }
    let kept = &file.0.board.lock().unwrap().kept;
    assert_ne!(kept.read(&(0..70)).unwrap(), big[..70]);
    let mut vault = Nova::open(tmp.path().join("vault")).unwrap();
    vault.set_peers(vec![local(server.port)]);
    vault.fetch_light(&owner.invite(&id, false).unwrap(), Some(&v.signer)).unwrap();
    assert_eq!(vault.contents(&hit, Some(&member)).err().unwrap(), crate::access::NO_KEY);
}

#[test]
fn a_part_that_nobody_has_fails_and_is_left_alone_for_a_while() {
    let tmp = tempfile::tempdir().unwrap();
    let big = body(3 * 1024 * 1024);
    let (owner, _, v) = publisher(tmp.path(), &IndexKeys::default(), &[("big", big.clone())]);
    let server = owner.serve_direct().unwrap();
    let node = reader(tmp.path(), "reader", server.port, &v.id, &v.signer);
    let (hit, member) = only(&node, "big");
    let file = Arc::new(node.contents(&hit, Some(&member)).unwrap());
    assert_eq!(file.read(0, 10).unwrap(), big[..10]);
    drop(server);
    file.0.board.lock().unwrap().idle.clear();
    assert!(file.read(2_000_000, 10).is_err());
    let again = Instant::now();
    assert!(file.read(2_000_000, 10).is_err());
    assert!(again.elapsed() < Duration::from_millis(200), "it was asked for again at once");
    assert_eq!(file.read(5, 10).unwrap(), big[5..15], "what arrived stays");
    // Closing ends a read that waits.
    let (waiting, started) = (file.clone(), Instant::now());
    let reading = std::thread::spawn(move || waiting.read(1_000_000, 10));
    std::thread::sleep(Duration::from_millis(100));
    file.close();
    assert!(reading.join().unwrap().is_err());
    assert!(started.elapsed() < Duration::from_secs(3));
}

/// Pass everything on to a server, or nothing if it is silent.
fn relay(port: u16, silent: Arc<std::sync::atomic::AtomicBool>) -> u16 {
    counted(port, silent, Arc::default())
}

/// Count what the server sends, too.
fn counted(port: u16, silent: Arc<std::sync::atomic::AtomicBool>, sent: Arc<std::sync::atomic::AtomicU64>) -> u16 {
    use std::io::{Read, Write};
    use std::sync::atomic::Ordering;
    let listener = std::net::TcpListener::bind(local(0)).unwrap();
    let own = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for near in listener.incoming().flatten() {
            let far = std::net::TcpStream::connect(local(port)).unwrap();
            for (mut from, mut into, replies) in [(&near, &far, false), (&far, &near, true)]
                .map(|(a, b, replies)| (a.try_clone().unwrap(), b.try_clone().unwrap(), replies))
            {
                let (silent, sent) = (silent.clone(), sent.clone());
                std::thread::spawn(move || {
                    let mut buffer = [0; 16 * 1024];
                    while let Ok(n @ 1..) = from.read(&mut buffer) {
                        sent.fetch_add(if replies { n as u64 } else { 0 }, Ordering::Relaxed);
                        if !silent.load(Ordering::Relaxed) && into.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    own
}

#[test]
fn a_peer_that_hangs_does_not_hold_up_a_read() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let big = body(6 * 1024 * 1024);
    let (owner, _, v) = publisher(tmp.path(), &IndexKeys::default(), &[("big", big.clone())]);
    let server = owner.serve_direct().unwrap();
    let mut node = reader(tmp.path(), "reader", server.port, &v.id, &v.signer);
    let (hit, member) = only(&node, "big");
    let quiet = [true, true, false].map(|silent| Arc::new(AtomicBool::new(silent)));
    let ports = quiet.each_ref().map(|silent| relay(server.port, silent.clone()));
    // Two of them take connections and say nothing.
    node.set_peers(ports.map(local).to_vec());
    let file = node.contents(&hit, Some(&member)).unwrap();
    let begun = Instant::now();
    assert_eq!(file.read(0, 100).unwrap(), big[..100]);
    assert!(begun.elapsed() < Duration::from_millis(1000), "{:?}", begun.elapsed());
    // From then on the one that delivers comes first.
    let begun = Instant::now();
    assert_eq!(file.read(3_000_000, 400_000).unwrap(), big[3_000_000..3_400_000]);
    assert!(begun.elapsed() < Duration::from_millis(350), "{:?}", begun.elapsed());
    // It falls silent, and another one is back.
    quiet[2].store(true, Ordering::Relaxed);
    quiet[0].store(false, Ordering::Relaxed);
    let begun = Instant::now();
    assert_eq!(file.read(5_000_000, 100).unwrap(), big[5_000_000..5_000_100]);
    assert!(begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
    assert!(file.0.board.lock().unwrap().flights.is_empty());
    // One that is slow and alone is not joined by others again and again.
    quiet[0].store(true, Ordering::Relaxed);
    let requests = file.0.board.lock().unwrap().requests;
    let back = quiet[0].clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        back.store(false, Ordering::Relaxed);
    });
    assert_eq!(file.read(2_000_000, 100).unwrap(), big[2_000_000..2_000_100]);
    let requests = file.0.board.lock().unwrap().requests - requests;
    assert!(requests <= 6, "{requests} requests");
    // The next file starts with that peer too.
    let next = node.contents(&hit, Some(&member)).unwrap();
    assert_eq!(next.0.board.lock().unwrap().peers.source, Some(local(ports[0]).into()));
    assert_eq!(next.read(0, 100).unwrap(), big[..100]);
}

#[test]
fn a_part_can_be_on_its_way_before_it_is_read() {
    let tmp = tempfile::tempdir().unwrap();
    let big = body(500_000);
    let (owner, _, v) = publisher(tmp.path(), &IndexKeys::default(), &[("big", big.clone()), ("empty", vec![])]);
    let server = owner.serve_direct().unwrap();
    let node = reader(tmp.path(), "reader", server.port, &v.id, &v.signer);
    let (hit, member) = only(&node, "big");
    let file = node.contents(&hit, Some(&member)).unwrap();
    file.begin(0);
    file.begin(0);
    file.begin(big.len() as u64);
    assert_eq!(file.0.board.lock().unwrap().requests, 1);
    let until = Instant::now() + Duration::from_secs(5);
    while file.loaded() == 0 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(file.loaded(), PART);
    assert_eq!(file.read(0, 5000).unwrap(), big[..5000]);
    assert_eq!(file.0.board.lock().unwrap().requests, 1);
    node.contents(&hit, Some(&only(&node, "empty").1)).unwrap().begin(0);
    owner.contents(&only(&owner, "big").0, Some(&member)).unwrap().begin(0);
}

#[test]
fn preserved_copies_are_read_before_any_peer_is_asked() {
    use crate::{protocol::range_key, replication::Policy};
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    // Nothing of it can shrink on the way.
    let mut noise = vec![0; 8 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut noise);
    let big = &noise[..5 * 1024 * 1024 + 12_345];
    let names: Vec<_> = (0..40).map(|i| format!("small{i:02}")).collect();
    let small = |i: usize| &noise[6 * 1024 * 1024 + i * 20_000..][..20_000];
    let mut files: Vec<_> = names.iter().enumerate().map(|(i, name)| (name.as_str(), small(i).to_vec())).collect();
    files.push(("big", big.to_vec()));
    let (owner, _, v) = publisher(tmp.path(), &IndexKeys::default(), &files);
    let server = owner.serve_direct().unwrap();

    let mut wrong = vec![];
    for some_missing in [false, true] {
        let sent = Arc::<std::sync::atomic::AtomicU64>::default();
        let port = counted(server.port, Arc::default(), sent.clone());
        let name = format!("volunteer{some_missing}");
        let node = reader(tmp.path(), &name, port, &v.id, &v.signer);
        let done = node.replicate(&v.id, Policy { budget: None, ..Default::default() }).unwrap();
        assert_eq!((done.failed, done.chunks_held), (0, done.chunks_total));
        let (hit, member) = only(&node, "big");
        let root = parse_hash(&member.root().unwrap()).unwrap();
        let mut absent = [0, 0];
        if some_missing {
            // Half of it is gone, the other half is damaged.
            let lose = |root: &Hash, start, damage: bool| {
                let key = format!("r{}", range_key(root, start));
                let dirs = crate::replication::object_dirs(node.directory());
                let path = dirs.iter().map(|dir| dir.join(&key)).find(|path| path.exists()).unwrap();
                let mut bytes = std::fs::read(&path).unwrap();
                std::fs::remove_file(&path).unwrap();
                if damage {
                    let middle = bytes.len() / 2;
                    bytes[middle] ^= 1;
                    std::fs::write(&path, bytes).unwrap();
                }
            };
            lose(&root, 2 * RANGE_BYTES, false);
            lose(&root, 3 * RANGE_BYTES, true);
            (10..20).for_each(|i| lose(&crate::files::hash_bytes(small(i)), 0, i % 2 == 0));
            absent = [2 * RANGE_BYTES, 10 * 20_000];
        }
        let mut check = |what: &str, before: u64, absent: u64| {
            let got = sent.load(Ordering::Relaxed) - before;
            println!("{what}, some missing: {some_missing}, absent {absent}, from peers {got}");
            // Requests for what is missing carry proofs.
            if got < absent || got > absent + absent / 8 {
                wrong.push(format!("{what}: {got} instead of {absent}"));
            }
        };

        let before = sent.load(Ordering::Relaxed);
        let file = node.contents(&hit, Some(&member)).unwrap();
        for start in (0..big.len()).step_by(300_000) {
            let end = big.len().min(start + 300_000);
            assert!(file.read(start as u64, 300_000).unwrap() == big[start..end]);
        }
        check("preview", before, absent[0]);

        let before = sent.load(Ordering::Relaxed);
        let mut fetcher = Fetcher::new(node.files.clone(), node.addresses());
        let mut have = vec![];
        fetcher.pieces(&root, big.len() as u64, RANGE_BYTES, &mut have).unwrap();
        assert!(have == big[1024 * 1024..2 * 1024 * 1024]);
        check("download after a failure", before, 0);

        let before = sent.load(Ordering::Relaxed);
        let out = tmp.path().join(name + "-out");
        node.download(&hit, &[], Some(&out), |_| {}).unwrap();
        for (name, bytes) in &files {
            assert!(std::fs::read(out.join("Folder").join(name)).unwrap() == *bytes, "{name}");
        }
        check("download", before, absent.iter().sum());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
