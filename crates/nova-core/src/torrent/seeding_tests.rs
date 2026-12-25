use super::{
    ledger,
    pieces::{Client, Layout},
    seeder::Seeder,
    swarm, Bridge, BridgeOptions, TORRENTS_DIR,
};
use crate::{
    bencode::{self, Value},
    bridges::Provider,
    entry::{Source, TorrentSource},
    files::FileStore,
    merkle, DownloadCancel, Hit, Nova, Turn, BITTORRENT, SEED,
};
use sha1::{Digest, Sha1};
use std::{
    collections::{BTreeSet, HashSet},
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn bytes(seed: usize, size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 31 + i / 253 + seed * 7) % 251) as u8).collect()
}

/// A node whose client knows these peers and nobody else.
fn node(dir: &Path, peers: Vec<SocketAddr>) -> Nova {
    let mut node = Nova::open(dir).unwrap();
    let options = BridgeOptions { initial_peers: peers, listen: true, disable_dht: true, offline: true };
    node.bridge = Arc::new(Bridge::with_options(dir, options));
    node.set_extension(BITTORRENT, true).unwrap();
    node
}

fn add(node: &Nova, torrent: &Path) -> Hit {
    let id = match node.indexes().unwrap().first() {
        Some(index) => index.id.clone(),
        None => node.create_index("Torrents").unwrap().id,
    };
    node.add_torrent(&id, &node.read_torrent(torrent).unwrap()).unwrap().0
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Another client that has some files, and their torrent.
struct Origin {
    bridge: Bridge,
    rt: tokio::runtime::Runtime,
    torrent: std::path::PathBuf,
    peer: SocketAddr,
}

/// The torrent of these files in this order. librqbit makes a wrong one if it finds an empty file last.
fn metainfo(files: &[(String, Vec<u8>)], unit: u32) -> Vec<u8> {
    let dict = |fields: Vec<(&str, Value)>| Value::Dict(fields.into_iter().map(|(k, v)| (k.into(), v)).collect());
    let content: Vec<u8> = files.iter().flat_map(|(_, data)| data).copied().collect();
    let pieces = content.chunks(unit as usize).flat_map(|piece| Sha1::digest(piece).to_vec()).collect();
    let files = files.iter().map(|(path, data)| {
        let path = path.split('/').map(|part| Value::Bytes(part.into())).collect();
        dict(vec![("length", Value::Int(data.len() as i64)), ("path", Value::List(path))])
    });
    let info = dict(vec![
        ("files", Value::List(files.collect())),
        ("name", Value::Bytes("shared".into())),
        ("piece length", Value::Int(unit.into())),
        ("pieces", Value::Bytes(pieces)),
    ]);
    bencode::encode(&dict(vec![("info", info)]))
}

fn origin(root: &Path, files: &[(String, Vec<u8>)], unit: u32) -> Origin {
    let dir = root.join("shared");
    for (path, data) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let options = BridgeOptions { listen: true, disable_dht: true, ..Default::default() };
    let bridge = Bridge::with_options(&root.join("origin"), options);
    let session = rt.block_on(bridge.session()).unwrap();
    let metainfo = metainfo(files, unit);
    let torrent = root.join("shared.torrent");
    fs::write(&torrent, &metainfo).unwrap();
    let options = librqbit::AddTorrentOptions {
        overwrite: true,
        output_folder: Some(dir.to_str().unwrap().into()),
        ..Default::default()
    };
    rt.block_on(session.add_torrent(librqbit::AddTorrent::from_bytes(metainfo), Some(options))).unwrap();
    let peer = local(session.listen_addr().unwrap().port());
    Origin { bridge, rt, torrent, peer }
}

fn stored(node: &Nova) -> u64 {
    let files = fs::read_dir(node.directory().join("files")).unwrap().flatten();
    files.filter(|f| f.file_name().len() == 64).map(|f| f.metadata().unwrap().len()).sum()
}

#[test]
fn files_of_a_torrent_arrive_together_and_are_seeded_after_a_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut files: Vec<_> = (0..40).map(|i| (format!("small/{i:02}.txt"), bytes(i, 900 + i * 700))).collect();
    files.push(("big.bin".into(), bytes(99, 6_000_000)));
    // The client never calls a file complete that comes after an empty one and starts within a piece.
    files.push(("empty".into(), vec![]));
    files.push(("later.bin".into(), bytes(98, 3_000_000)));
    files.push(("last".into(), vec![]));
    let total: usize = files.iter().map(|(_, data)| data.len()).sum();
    let origin = origin(root, &files, 65536);
    let first = root.join("first");
    let reader = node(&first, vec![origin.peer]);
    let hit = add(&reader, &origin.torrent);
    let out = root.join("out");
    let (mut together, mut last) = (0, 0);
    let paths = reader
        .download(&hit, &[], Some(&out), |p| {
            let folder = p.folder.unwrap();
            together = together.max(folder.beside.len());
            assert!(folder.done <= folder.total, "{} of {}", folder.done, folder.total);
            assert_eq!(folder.total, total as u64);
            last = folder.done;
        })
        .unwrap();
    assert_eq!(paths.len(), files.len());
    for (path, data) in &files {
        assert!(fs::read(out.join("shared").join(path)).unwrap() == *data, "{path}");
    }
    assert!(together > 0, "files came one by one");
    assert!(last > 0);
    // One copy in the store, one in the downloads folder, and none for the client.
    assert!(!first.join(TORRENTS_DIR).join(hit.file.fields["infohash"].as_str().unwrap()).exists());
    let info = stored(&reader) - total as u64;
    assert!(info < 20_000, "{info} bytes besides the files");
    drop(reader);
    origin.rt.block_on(origin.bridge.stop());

    // The program starts again.
    let seeder = node(&first, vec![]);
    seeder.keep_seeding();
    until("nothing is seeded", || !seeder.seeding().is_empty());
    let status = seeder.seeding().remove(0);
    assert_eq!((status.name.as_str(), status.size, status.uploaded), ("shared", total as u64, 0));
    assert_eq!(
        seeder.are_seeded(&[hit.clone(), Hit { file: Default::default(), ..hit.clone() }]).unwrap(),
        [true, false]
    );
    let peer = local(seeder.bridge.seeder.lock().unwrap().as_ref().unwrap().port());
    let second = node(&root.join("second"), vec![peer]);
    let copy = add(&second, &origin.torrent);
    second.download(&copy, &[], Some(&root.join("again")), |_| {}).unwrap();
    for (path, data) in &files {
        assert!(fs::read(root.join("again/shared").join(path)).unwrap() == *data, "{path}");
    }
    let uploaded = seeder.seeding()[0].uploaded;
    assert!(uploaded >= total as u64, "{uploaded} of {total}");

    // Settings apply at once, also those of another process.
    seeder.set_option(BITTORRENT, SEED, false).unwrap();
    until("still seeding", || seeder.seeding().is_empty());
    assert!(!seeder.are_seeded(std::slice::from_ref(&hit)).unwrap()[0] && seeder.seeded().unwrap().len() == 1);
    seeder.set_option(BITTORRENT, SEED, true).unwrap();
    until("not seeding again", || !seeder.seeding().is_empty());

    // Ending it frees the space, and the downloads stay.
    let member = seeder.folder_files(&hit).unwrap().into_iter().find(|f| f.path == "big.bin").unwrap();
    let one = Hit { file: hit.file.member(&member), ..hit.clone() };
    assert!(seeder.contents(&one, None).unwrap().read(0, 1000).unwrap() == files[40].1[..1000]);
    assert_eq!(seeder.stop_seeding(&one).unwrap(), 6_000_000);
    until("the file is still seeded", || seeder.seeding()[0].size == total as u64 - 6_000_000);
    assert_eq!(seeder.are_seeded(&[one.clone(), hit.clone()]).unwrap(), [false, true]);
    assert_eq!(seeder.stop_seeding(&hit).unwrap(), total as u64 - 6_000_000);
    until("still seeding", || seeder.seeding().is_empty());
    assert_eq!(stored(&seeder), info);
    assert_eq!(fs::read(out.join("shared/big.bin")).unwrap().len(), 6_000_000);
}

#[test]
fn a_paused_torrent_goes_on_with_the_same_files() {
    let tmp = tempfile::tempdir().unwrap();
    let files: Vec<_> = (0..4).map(|i| (format!("{i}.bin"), bytes(i, 900_000))).collect();
    let origin = origin(tmp.path(), &files, 65536);
    let reader = node(&tmp.path().join("reader"), vec![origin.peer]);
    // Without a limit all files are here before a pause has any effect.
    let sender = origin.rt.block_on(origin.bridge.session()).unwrap();
    sender.ratelimits.set_upload_bps(std::num::NonZeroU32::new(1_000_000));
    let hit = add(&reader, &origin.torrent);
    let (cancel, turn) = (DownloadCancel::new(), std::sync::Mutex::new(DownloadCancel::new()));
    let all = Arc::new((0..4).collect::<HashSet<_>>());
    let (mut turns, mut pauses) = (0, 0);
    let choose = |_: &[crate::FileEntry], pending: &BTreeSet<usize>| {
        turns += 1;
        if turns > 1 {
            // Longer than it takes to stop the client.
            std::thread::sleep(Duration::from_millis(if turns == 2 { 600 } else { 0 }));
        }
        *turn.lock().unwrap() = cancel.child_token();
        let cancel = turn.lock().unwrap().clone();
        Ok(Turn { file: *pending.first().unwrap(), cancel, beside: Some(all.clone()) })
    };
    let progress = |p: crate::Progress| {
        if p.via == "BitTorrent" && p.blocks.is_some() && pauses < 2 {
            pauses += 1;
            turn.lock().unwrap().cancel();
        }
    };
    let (stop, late) = (cancel.clone(), std::sync::mpsc::channel::<()>());
    std::thread::spawn(move || {
        late.1.recv_timeout(Duration::from_secs(20)).is_err_and(|_| {
            stop.cancel();
            true
        })
    });
    let out = tmp.path().join("out");
    let got = reader.download_scheduled(&hit, &[], Some(&out), &cancel, choose, progress, |_, _| {});
    assert_eq!((got.map(|paths| paths.len()), pauses), (Ok(4), 2));
    let _ = late.0.send(());
}

#[test]
fn paused_files_wait_and_downloads_of_one_torrent_share_the_client() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let files: Vec<_> = (0..6).map(|i| (format!("{i}.bin"), bytes(i, 400_000))).collect();
    let origin = origin(root, &files, 65536);
    let reader = node(&root.join("reader"), vec![origin.peer]);
    let hit = add(&reader, &origin.torrent);
    let cancel = DownloadCancel::new();
    let hold = cancel.child_token();
    // Two files at first, then the rest without the last one, until that is all there is.
    let tiers: Vec<Arc<HashSet<usize>>> =
        [vec![0, 1], vec![2, 3, 4], vec![5]].map(|rows| Arc::new(HashSet::from_iter(rows))).into();
    let mut seen = vec![];
    let choose = |rows: &[crate::FileEntry], pending: &BTreeSet<usize>| {
        assert_eq!(rows.len(), 6);
        let tier = tiers.iter().find(|t| t.iter().any(|i| pending.contains(i))).unwrap();
        let file = *pending.iter().find(|i| tier.contains(i)).unwrap();
        Ok(Turn { file, cancel: hold.child_token(), beside: Some(tier.clone()) })
    };
    let other = std::thread::scope(|scope| {
        let other = scope.spawn(|| {
            let only = ["3.bin".to_string(), "5.bin".into()];
            reader.download(&hit, &only, Some(&root.join("other")), |_| {}).unwrap()
        });
        let mut order = vec![];
        reader
            .download_scheduled(
                &hit,
                &[],
                Some(&root.join("out")),
                &cancel,
                choose,
                |p| seen.extend(p.folder.unwrap().beside.into_iter().map(|b| b.0)),
                |file, _| order.push(file.path.clone().unwrap()),
            )
            .unwrap();
        assert_eq!(order.len(), 6);
        let place = |name: &str| order.iter().position(|p| p == name).unwrap();
        assert!(place("0.bin").max(place("1.bin")) < 2 && place("5.bin") == 5, "{order:?}");
        other.join().unwrap()
    });
    assert_eq!(other.len(), 2);
    for (i, (name, data)) in files.iter().enumerate() {
        assert!(fs::read(root.join("out/shared").join(name)).unwrap() == *data);
        if i == 3 || i == 5 {
            assert!(fs::read(root.join("other/shared").join(name)).unwrap() == *data);
        }
    }
    assert!(reader.bridge.downloading().is_empty());
    let folder = reader.directory().join(TORRENTS_DIR).join(hit.file.fields["infohash"].as_str().unwrap());
    assert!(!folder.exists());
}

#[test]
fn an_interrupted_torrent_goes_on_where_it_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let files = [("a.bin".to_string(), bytes(1, 30_000_000)), ("b.bin".into(), bytes(2, 20_000_000))];
    let origin = origin(root, &files, 65536);
    let dir = root.join("reader");
    let reader = node(&dir, vec![origin.peer]);
    let hit = add(&reader, &origin.torrent);
    let cancel = DownloadCancel::new();
    let stop = |p: crate::Progress| {
        if p.folder.unwrap().done > 0 {
            cancel.cancel();
        }
    };
    let out = root.join("out");
    let result = reader.download_cancellable(&hit, &[], Some(&out), &cancel, stop, |_, _| {});
    // A fast computer has all of it by the first look.
    if let Err(error) = result {
        assert_eq!(error, crate::DOWNLOAD_CANCELLED);
        assert!(dir.join(TORRENTS_DIR).join(hit.file.fields["infohash"].as_str().unwrap()).exists());
    }
    drop(reader);
    let reader = node(&dir, vec![origin.peer]);
    let mut first = None;
    reader
        .download(&hit, &[], Some(&out), |p| {
            let done = p.folder.unwrap().done;
            if done > 0 {
                first.get_or_insert(done);
            }
        })
        .unwrap();
    for (path, data) in &files {
        assert!(fs::read(out.join("shared").join(path)).unwrap() == *data);
    }
    assert!(!dir.join(TORRENTS_DIR).join(hit.file.fields["infohash"].as_str().unwrap()).exists());
}

#[test]
fn copies_from_earlier_versions_are_removed_once_the_store_has_them() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let files = [("a.bin".to_string(), bytes(1, 300_000)), ("sub/b.bin".into(), bytes(2, 200_000))];
    let origin = origin(root, &files, 65536);
    let dir = root.join("reader");
    let reader = node(&dir, vec![]);
    let hit = add(&reader, &origin.torrent);
    let old = dir.join(TORRENTS_DIR).join(hit.file.fields["infohash"].as_str().unwrap());
    fs::create_dir_all(old.join("sub")).unwrap();
    fs::create_dir_all(dir.join(TORRENTS_DIR).join("ab".repeat(20))).unwrap();
    for (path, data) in &files {
        fs::write(old.join(path), data).unwrap();
    }
    reader.files.import_bytes(&files[0].1).unwrap();
    reader.keep_seeding();
    until("the copy is still there", || !old.join("a.bin").exists());
    until("the file is not seeded", || reader.seeding().first().is_some_and(|s| s.size == 300_000));
    // The other one is nowhere else.
    assert!(old.join("sub/b.bin").exists() && old.join(".nova-checked").exists());
    assert!(dir.join(TORRENTS_DIR).join("ab".repeat(20)).exists(), "an unknown folder is not touched");
}

const V2: &[u8] = include_bytes!("../../tests/fixtures/v2.torrent");

/// The v2 fixture in a store, with these of its files.
fn v2_seed(dir: &Path, numbers: &[usize]) -> (FileStore, TorrentSource, Layout) {
    let store = FileStore::open(&dir.join("files")).unwrap();
    let (entry, _) = super::import(&store, V2, &Default::default()).unwrap();
    let Some(Source::TorrentV2(source)) = entry.source else { panic!() };
    let info = bencode::parse_torrent(V2).unwrap().info;
    let layout = Layout::parse(&info, &source).unwrap();
    for &n in numbers {
        let (start, end, _) = layout.offsets[n];
        let data: Vec<u8> =
            (0..(end - start) as usize).map(|i| ((i * 101 + i / 256 + i / 65536 * 13) % 251) as u8).collect();
        let (root, size) = store.import_bytes(&data).unwrap();
        ledger::hold(dir, &source, n as u64, &root, size, true).unwrap();
    }
    (store, source, layout)
}

#[test]
fn v2_torrents_are_seeded_with_their_hashes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (store, source, layout) = v2_seed(dir, &[0, 2, 5]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let seeder = rt.block_on(Seeder::start(store.clone(), 0, false, true)).unwrap();
    rt.block_on(async { seeder.set(ledger::seeds(dir).unwrap()) });
    let status = seeder.status().remove(0);
    assert_eq!((status.name.as_str(), status.infohash), ("data", hex::encode(&source.infohash)));

    crate::extensions::set_enabled(dir, BITTORRENT, true).unwrap();
    swarm::TEST_PEER.set(Some(local(seeder.port())));
    let mut client = Client::new(dir, layout.swarm(&source)).unwrap();
    swarm::TEST_PEER.set(None);
    for piece in [0, 1, 3, 5, 12] {
        let block = layout.block(piece);
        assert!(block.verifies(&client.fetch(piece, &block).unwrap()), "piece {piece}");
    }
    // Other clients ask for whole blocks, also where a file ends.
    let mut raw = std::net::TcpStream::connect(local(seeder.port())).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut hello = swarm::HELLO.to_vec();
    hello.extend([0; 8]);
    hello.extend(&source.infohash[..20]);
    hello.extend([9; 20]);
    raw.write_all(&hello).unwrap();
    raw.write_all(&[0, 0, 0, 1, 2]).unwrap();
    raw.read_exact(&mut hello).unwrap();
    let next = |mut from: &std::net::TcpStream| {
        let mut size = [0; 4];
        from.read_exact(&mut size).unwrap();
        let mut message = vec![0; u32::from_be_bytes(size) as usize];
        from.read_exact(&mut message).unwrap();
        message
    };
    assert_eq!(next(&raw)[0], 5);
    assert_eq!(next(&raw), [1]);
    let request: Vec<u8> = [13u32, 0, 0, 16384].iter().flat_map(|n| n.to_be_bytes()).collect();
    let request = [&request[..4], &[6], &request[4..]].concat();
    raw.write_all(&request).unwrap();
    let piece = next(&raw);
    assert_eq!((piece[0], piece.len()), (7, 9 + 16384));
    assert!(layout.block(0).verifies(&piece[9..9 + 1097]) && piece[9 + 1097..].iter().all(|b| *b == 0));
    // More than a piece is refused.
    raw.write_all(&[&request[..9], &65536u32.to_be_bytes(), &request[13..]].concat()).unwrap();
    assert!(matches!(raw.read(&mut [0; 1]), Ok(0) | Err(_)));

    // A file that is not here is not offered.
    assert_eq!((client.observed(5), client.observed(6)), (Some(1), Some(0)));
    assert!(client.fetch(6, &layout.block(6)).is_err());

    // The peer that checks each block asks for the hashes below a piece, with the proof up to the root.
    let bencode::PieceHashes::Merkle(pieces) = &layout.hashes else { panic!() };
    let layer: Vec<u8> = pieces[1..6].iter().flat_map(|p| p.root).collect();
    let root = merkle::layer_root(&layer, 2).unwrap();
    let ask = |base: u32, index: u32, length: u32, proof: u32| {
        let fields: Vec<u8> = [base, index, length, proof].iter().flat_map(|n| n.to_be_bytes()).collect();
        rt.block_on(seeder.hashes(&source.infohash, &[&root[..], &fields].concat()))
    };
    // 18 blocks of data make a tree of 5 levels over the blocks.
    for (base, index, length, proof) in
        [(0, 0, 32, 0), (0, 0, 4, 4), (0, 4, 4, 4), (0, 16, 4, 4), (0, 20, 2, 4), (2, 0, 8, 0), (2, 4, 2, 2)]
    {
        let nodes = ask(base, index, length, proof).unwrap_or_else(|| panic!("{base} {index} {length} {proof}"));
        let mut nodes = nodes.chunks_exact(32).map(|n| <[u8; 32]>::try_from(n).unwrap()).collect::<Vec<_>>();
        let proofs = nodes.split_off(length as usize);
        let levels = length.ilog2();
        assert_eq!(proofs.len(), (proof + 1).saturating_sub(levels) as usize);
        let mut top = merkle::fold(&mut nodes.into_iter(), base as u8, levels as u8);
        let mut at = index >> levels;
        for (i, sibling) in proofs.into_iter().enumerate() {
            let pair = if at & 1 == 0 { [top, sibling] } else { [sibling, top] };
            top = merkle::fold(&mut pair.into_iter(), base as u8 + levels as u8 + i as u8, 1);
            at >>= 1;
        }
        assert_eq!(top, root, "{base} {index} {length} {proof}");
    }
    for (base, index, length, proof) in
        [(0, 0, 3, 0), (0, 2, 4, 0), (0, 32, 2, 0), (6, 0, 2, 0), (0, 0, 64, 0), (0, 0, 1, 0), (0, 0, 2, 9)]
    {
        assert!(ask(base, index, length, proof).is_none(), "{base} {index} {length} {proof}");
    }
}

#[test]
fn private_torrents_keep_their_trackers_here_and_are_not_published() {
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path().join("node")).unwrap();
    node.generate_key("K", None).unwrap();
    node.set_extension(BITTORRENT, true).unwrap();
    let key = "https://tracker.example/0123456789abcdef0123456789abcdef/announce";
    let torrent = |private: bool, trackers: &[&str]| {
        let mut info = std::collections::BTreeMap::from([
            (b"length".to_vec(), bencode::Value::Int(5)),
            (b"name".to_vec(), bencode::Value::Bytes(format!("sample {private}").into())),
            (b"piece length".to_vec(), bencode::Value::Int(16384)),
            (b"pieces".to_vec(), bencode::Value::Bytes(vec![1; 20])),
        ]);
        if private {
            info.insert(b"private".to_vec(), bencode::Value::Int(1));
        }
        let info = bencode::encode(&bencode::Value::Dict(info));
        let trackers: Vec<_> = trackers.iter().map(|t| t.to_string()).collect();
        bencode::torrent_file(&info, &trackers).unwrap()
    };
    let id = node.create_index("Mine").unwrap().id;
    let source = |hit: &Hit| Source::from_json(hit.file.source.as_ref().unwrap()).unwrap().torrent().unwrap().clone();
    let path = tmp.path().join("a.torrent");
    fs::write(&path, torrent(false, &["udp://open.example:1", key])).unwrap();
    let open = add(&node, &path);
    assert_eq!(source(&open).trackers, ["udp://open.example:1"]);
    assert_eq!(ledger::with_trackers(node.directory(), &source(&open)).trackers, [key, "udp://open.example:1"]);
    // An index of an earlier version still has the key.
    let database = crate::index::local_index(node.directory(), &id).unwrap();
    let mut old = Source::from_json(open.file.source.as_ref().unwrap()).unwrap();
    old.torrent_mut().unwrap().trackers = vec![key.into(), "udp://open.example:1".into()];
    let row = crate::FileEntry { source: Some(old.to_json()), ..open.file.clone() };
    crate::index::replace(&database, &open.file, &row).unwrap();
    let version = node.publish(&id, "K", None).unwrap();
    assert_eq!(source(&node.file(&id, open.file.id).unwrap()).trackers, ["udp://open.example:1"]);
    // Nothing that readers can get has it.
    let mut read = 0;
    for file in fs::read_dir(node.directory().join("files")).unwrap().flatten() {
        let data = fs::read(file.path()).unwrap();
        assert!(!data.windows(32).any(|w| w == b"0123456789abcdef0123456789abcdef"));
        read += 1;
    }
    assert!(read > 2, "{read} files");
    assert!(!version.id.is_empty());

    fs::write(&path, torrent(true, &["udp://closed.example:1"])).unwrap();
    let closed = add(&node, &path);
    assert!(source(&closed).trackers.is_empty());
    assert_eq!(ledger::with_trackers(node.directory(), &source(&closed)).trackers, ["udp://closed.example:1"]);
    let error = node.publish(&id, "K", None).err().unwrap();
    assert!(error.contains("“sample true” is a private torrent"), "{error}");
    node.remove_file(&id, closed.file.id).unwrap();
    // The same torrent again, now with a key of its own.
    fs::write(&path, torrent(false, &["https://other.example/?passkey=1"])).unwrap();
    assert_eq!(add(&node, &path).file.id, open.file.id);
    assert_eq!(ledger::with_trackers(node.directory(), &source(&open)).trackers.len(), 3);
}
