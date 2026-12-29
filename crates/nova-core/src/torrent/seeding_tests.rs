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
    merkle, DownloadCancel, Hit, Nova, Turn, BITTORRENT,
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
fn a_standalone_torrent_folder_survives_restart_without_an_index_or_original_torrent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let files = [("one.bin".into(), bytes(1, 50_000)), ("more/two.bin".into(), bytes(2, 42_000))];
    let origin = origin(root, &files, 16384);
    let profile = root.join("standalone");
    let out = root.join("out");
    let reader = node(&profile, vec![origin.peer]);
    let torrent = reader.read_torrent(&origin.torrent).unwrap();
    let hit = reader.torrent_download(&torrent).unwrap();
    reader.enqueue(&hit, &[], Some(&out), String::new());
    drop(reader);
    fs::remove_file(&origin.torrent).unwrap();
    let reader = node(&profile, vec![origin.peer]);
    let item = reader.queued().unwrap().pop().unwrap();
    assert!(item.resumed && item.hit.is_standalone_torrent());
    assert_eq!(reader.folder_files(&item.hit).unwrap().len(), 2);
    let paths = reader.download(&item.hit, &[], item.folder.as_deref(), |_| {}).unwrap();
    assert_eq!(paths.len(), 2);
    for (path, data) in files {
        assert_eq!(fs::read(out.join("shared").join(path)).unwrap(), data);
    }
    assert!(reader.indexes().unwrap().is_empty());
    assert_eq!(reader.download_paths(&[hit]).unwrap(), [Some(out.join("shared"))]);
    origin.rt.block_on(origin.bridge.stop());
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
    for dir in [out.join("shared"), out.join("shared/small")] {
        assert!(!fs::read_dir(dir).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "nova-part")));
    }
    assert!(together > 0, "files came one by one");
    assert!(last > 0);
    // Only the download holds payload bytes.
    assert!(!first.join(TORRENTS_DIR).join(hit.file.fields["infohash"].as_str().unwrap()).exists());
    let info = stored(&reader);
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
    seeder.set_extension(BITTORRENT, false).unwrap();
    until("still seeding", || seeder.seeding().is_empty());
    assert!(!seeder.are_seeded(std::slice::from_ref(&hit)).unwrap()[0] && seeder.seeded().unwrap().len() == 1);
    seeder.set_extension(BITTORRENT, true).unwrap();
    until("not seeding again", || !seeder.seeding().is_empty());

    // Ending it frees the space, and the downloads stay.
    let member = seeder.folder_files(&hit).unwrap().into_iter().find(|f| f.path == "big.bin").unwrap();
    let one = Hit { file: hit.file.member(&member), ..hit.clone() };
    assert!(seeder.contents(&one, None).unwrap().read(0, 1000).unwrap() == files[40].1[..1000]);
    assert_eq!(seeder.stop_seeding(&one).unwrap(), 0);
    until("the file is still seeded", || seeder.seeding().first().is_some_and(|s| s.size == total as u64 - 6_000_000));
    assert_eq!(seeder.are_seeded(&[one.clone(), hit.clone()]).unwrap(), [false, true]);
    assert_eq!(seeder.stop_seeding(&hit).unwrap(), 0);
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
        assert!(fs::read_dir(out.join("shared")).unwrap().flatten().any(|f| f
            .path()
            .extension()
            .is_some_and(|e| e == "nova-part")
            && f.metadata().unwrap().len() > 0));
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
        ledger::hold(dir, &source, n as u64, &root, size).unwrap();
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
    // Re-importing also picks up new public trackers without duplicating old ones.
    let extra = "https://second.example/announce";
    fs::write(&path, torrent(false, &[extra, "udp://open.example:1"])).unwrap();
    let again = add(&node, &path);
    assert_eq!(again.file.id, open.file.id);
    assert_eq!(source(&again).trackers, source(&open).trackers);
    let merged = ledger::with_trackers(node.directory(), &source(&again));
    assert_eq!(merged.trackers.len(), 4);
    assert!(merged.trackers.iter().any(|url| url == extra));
}

#[test]
fn deleting_a_transfer_withdraws_only_its_saved_members_even_after_restart() {
    use crate::TransferChange;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let profile = root.join("profile");
    let out = root.join("out");
    let data = root.join("album");
    fs::create_dir(&data).unwrap();
    for name in ["a", "b"] {
        fs::write(data.join(name), bytes(1, 262144)).unwrap();
    }
    let torrent = crate::Torrent::create(&data, &root.join("album.torrent"), &[], false).unwrap();
    let first = node(&profile, vec![]);
    let hit = first.torrent_download(&torrent).unwrap();
    first.seed_existing(&hit, &data).unwrap();
    first.download(&hit, &["a".into()], Some(&out), |_| {}).unwrap();
    drop(first);
    let reader = node(&profile, vec![]);
    let target = reader.transfer_at(&out.join("album")).unwrap();
    let saved = out.join("album/a");
    let before = stored(&reader);
    fs::write(&saved, "edited").unwrap();
    assert!(reader.change_transfer(&target, &TransferChange::Delete { files: true }).is_err());
    assert_eq!(reader.seeded().unwrap()[0].files, 2);
    reader.change_transfer(&target, &TransferChange::Delete { files: false }).unwrap();
    assert_eq!(fs::read(&saved).unwrap(), b"edited");
    assert_eq!(reader.seeded().unwrap()[0].files, 1);
    assert_eq!(stored(&reader), before);
    reader.download(&hit, &["b".into()], Some(&out), |_| {}).unwrap();
    assert_eq!(fs::read(out.join("album/b")).unwrap(), bytes(1, 262144));
    reader.keep_seeding();
    until("not seeding", || !reader.seeding().is_empty());
    let target = reader.transfer_at(&out.join("album")).unwrap();
    reader.change_transfer(&target, &TransferChange::Delete { files: true }).unwrap();
    assert!(!out.join("album/b").exists() && saved.exists());
    assert_eq!(stored(&reader), before);
    assert!(reader.seeding().is_empty() && reader.seeded().unwrap().is_empty());
    assert!(node(&profile, vec![]).seeded().unwrap().is_empty());
    assert!(data.join("b").exists());
}

#[test]
fn creation_and_local_seeding_verify_boundaries_before_enrollment() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let folder = dir.join("bundle");
    fs::create_dir_all(folder.join("sub")).unwrap();
    let first = bytes(0, 200_000);
    let last = bytes(1, 80_000);
    fs::write(folder.join("sub/end"), &last).unwrap();
    fs::write(folder.join("a"), &first).unwrap();
    fs::write(folder.join("empty"), []).unwrap();
    let output = dir.join("bundle.torrent");
    let tracker = "https://example.org/announce?passkey=secret".to_string();
    let torrent = crate::Torrent::create(&folder, &output, std::slice::from_ref(&tracker), true).unwrap();
    assert!(torrent.folder);
    let raw = fs::read(&output).unwrap();
    let parsed = bencode::parse_torrent(&raw).unwrap();
    assert!(parsed.private);
    assert_eq!(parsed.trackers, [tracker]);
    assert_eq!(parsed.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a", "empty", "sub/end"]);
    let expected: Vec<_> = [first.clone(), last.clone()].concat().chunks(262144).flat_map(Sha1::digest).collect();
    assert!(matches!(parsed.pieces,bencode::PieceHashes::Sha1(ref got) if *got==expected));
    assert!(crate::Torrent::create(&folder, &output, &[], false).is_err());
    assert_eq!(fs::read(&output).unwrap(), raw);

    let n = node(&dir.join("profile"), vec![]);
    let hit = add(&n, &output);
    assert_eq!(n.torrent_status(&hit).unwrap().unwrap().trackers, ["https://example.org"]);
    let before = stored(&n);
    fs::write(folder.join("sub/end"), bytes(2, last.len())).unwrap();
    assert!(n.seed_existing(&hit, &folder).unwrap_err().contains("verification"));
    assert!(n.seeded().unwrap().is_empty());
    assert_eq!(stored(&n), before);
    fs::write(folder.join("sub/end"), &last).unwrap();
    n.seed_existing(&hit, &folder).unwrap();
    n.seed_existing(&hit, &folder).unwrap();
    let seeded = n.seeded().unwrap();
    assert_eq!((seeded.len(), seeded[0].size, seeded[0].files), (1, 280000, 3));
    assert_eq!(stored(&n), before);
    let out = dir.join("out");
    n.download(&hit, &[], Some(&out), |_| {}).unwrap();
    assert_eq!(fs::read(out.join("bundle/sub/end")).unwrap(), last);
    assert_eq!(fs::read(out.join("bundle/a")).unwrap(), first);
}

#[test]
fn removing_the_last_own_listing_retires_a_seed_even_while_the_bridge_is_off() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("profile");
    let data = tmp.path().join("sample.txt");
    let output = tmp.path().join("sample.torrent");
    fs::write(&data, "original data").unwrap();
    crate::Torrent::create(&data, &output, &[], false).unwrap();
    let n = node(&base, vec![]);
    let first = add(&n, &output);
    n.seed_existing(&first, &data).unwrap();
    let second = n.create_index("Second").unwrap().id;
    let (other, _) = n.add_torrent(&second, &n.read_torrent(&output).unwrap()).unwrap();
    n.remove_selected(&first).unwrap();
    assert_eq!(n.seeded().unwrap().len(), 1);
    assert!(n.remove_selected(&first).is_err());
    n.set_extension(BITTORRENT, false).unwrap();
    n.remove_file(&second, other.file.id).unwrap();
    assert!(n.seeded().unwrap().is_empty());
    drop(n);
    let n = node(&base, vec![]);
    assert!(n.seeded().unwrap().is_empty());
    let hit = add(&n, &output);
    n.seed_existing(&hit, &data).unwrap();
    assert_eq!(n.seeded().unwrap().len(), 1);
    n.delete_index(&hit.index_id).unwrap();
    assert!(n.seeded().unwrap().is_empty());
    assert_eq!(fs::read_to_string(data).unwrap(), "original data");
}

#[test]
fn seeded_counters_survive_restart_and_each_limit_can_pause_without_deleting() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = dir.join("some.data");
    fs::write(&path, bytes(0, 16384)).unwrap();
    let output = dir.join("one.torrent");
    let torrent = crate::Torrent::create(&path, &output, &[], false).unwrap();
    let base = dir.join("node");
    let n = node(&base, vec![]);
    let hit = add(&n, &output);
    n.seed_existing(&hit, &path).unwrap();
    let mut options = n.torrent_settings().unwrap();
    options.seed_ratio = 1.;
    n.set_torrent_settings(options.clone()).unwrap();
    n.keep_seeding();
    until("start", || !n.seeding().is_empty());
    let port = n.bridge.seeder.lock().unwrap().as_ref().unwrap().port();
    let other = node(&dir.join("other"), vec![local(port)]);
    let copy = add(&other, &output);
    other.download(&copy, &[], Some(&dir.join("out")), |_| {}).unwrap();
    until("ratio limit", || n.seeding().is_empty());
    let s = n.torrent_status(&hit).unwrap().unwrap();
    assert_eq!((s.state, s.ratio, s.time_left_seconds), ("Limit reached", 1., Some(0)));
    drop(n);
    let n = node(&base, vec![]);
    assert!(n.seeded().unwrap()[0].activity.limit_reached);
    options.seed_ratio = 0.;
    options.seed_minutes = 1;
    n.set_torrent_settings(options.clone()).unwrap();
    let elapsed = n.torrent_status(&hit).unwrap().unwrap().seeded_seconds;
    let db = super::activity::open(&base).unwrap();
    // Account for a previous run, leaving at most one second of the time budget.
    super::activity::seed(&db, &torrent.infohash, 0, 59000 - elapsed * 1000, None).unwrap();
    n.keep_seeding();
    until("time limit", || n.seeded().unwrap()[0].activity.limit_reached);
    assert!(n.seeding().is_empty());
    options.seed_minutes = 0;
    n.set_torrent_settings(options.clone()).unwrap();
    until("resume", || !n.seeding().is_empty());
    assert_eq!(n.seeded().unwrap()[0].activity.uploaded, 16384);
    assert!(path.is_file());
}

#[test]
fn existing_v2_data_is_verified_including_short_final_pieces() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let n = node(&dir.join("node"), vec![]);
    let torrent = dir.join("data.torrent");
    fs::write(&torrent, V2).unwrap();
    let hit = add(&n, &torrent);
    let folder = dir.join("data");
    for f in bencode::parse_torrent(V2).unwrap().files {
        let path = folder.join(f.path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data: Vec<_> = (0..f.length).map(|i| ((i * 101 + i / 256 + i / 65536 * 13) % 251) as u8).collect();
        fs::write(path, data).unwrap();
    }
    n.seed_existing(&hit, &folder).unwrap();
    assert_eq!(n.seeded().unwrap()[0].size, hit.file.size);
}

#[test]
fn unsafe_torrent_paths_and_creation_inputs_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let folder = base.join("folder");
    fs::create_dir(&folder).unwrap();
    let output = base.join("test.torrent");
    assert!(crate::Torrent::create(&folder, &output, &[], false).is_err());
    fs::write(base.join("outside"), b"x").unwrap();
    let n = node(&base.join("node"), vec![]);
    fs::write(&output, metainfo(&[("../outside".into(), vec![b'x'])], 16384)).unwrap();
    let index = n.create_index("local").unwrap();
    if let Ok((hit, _)) = n.add_torrent(&index.id, &n.read_torrent(&output).unwrap()) {
        assert!(n.seed_existing(&hit, &folder).is_err());
    }
    assert!(n.seeded().unwrap().is_empty());
    let file = base.join("outside");
    let invalid = base.join("invalid.torrent");
    assert!(crate::Torrent::create(&file, &invalid, &[], true).is_err());
    assert!(crate::Torrent::create(&file, &invalid, &["file:///tmp/invalid".into()], false).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&file, folder.join("link")).unwrap();
        assert!(crate::Torrent::create(&folder, &invalid, &[], false).is_err());
        fs::write(&output, metainfo(&[("link".into(), vec![b'x'])], 16384)).unwrap();
        let hit = add(&n, &output);
        assert!(n.seed_existing(&hit, &folder).is_err());
    }
}

#[test]
fn active_preview_seeks_verified_pieces_and_partials_move_with_the_queue() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = bytes(47, 24 * 1024 * 1024);
    let origin = origin(root, &[("movie.mkv".into(), file.clone())], 65536);
    let sender = origin.rt.block_on(origin.bridge.session()).unwrap();
    sender.ratelimits.set_upload_bps(std::num::NonZeroU32::new(1_500_000));
    let dir = root.join("profile");
    let reader = node(&dir, vec![origin.peer]);
    let hit = add(&reader, &origin.torrent);
    let member = reader.folder_files(&hit).unwrap().remove(0);
    let old = root.join("old");
    let volume = std::env::var_os("NOVA_TEST_SECOND_VOLUME").map(|dir| tempfile::tempdir_in(dir).unwrap());
    let new = volume.as_ref().map_or(root, |d| d.path()).join("new");
    fs::create_dir_all(new.join("shared")).unwrap();
    fs::write(new.join("shared/movie.mkv"), b"unrelated").unwrap();
    let item = reader.enqueue(&hit, &[], Some(&old), String::new());
    let cancel = DownloadCancel::new();
    let choose = |_: &[crate::FileEntry], _: &BTreeSet<usize>| Ok(Turn::new(0, cancel.child_token()));
    let mut checked = false;
    let result = reader.download_queued(
        &item,
        &cancel,
        choose,
        |progress| {
            if checked || progress.done == 0 || progress.via != "BitTorrent" {
                return;
            }
            let preview = reader.contents(&hit, Some(&member)).unwrap();
            let session = reader.bridge.session.try_lock().unwrap().clone().unwrap();
            let id = session.with_torrents(|t| t.next().unwrap().0);
            let api = librqbit::Api::new(session, None);
            let have = || api.api_dump_haves(librqbit::api::TorrentIdOrHash::Id(id)).unwrap().0;
            let bits = have();
            let missing = (80..300).rev().find(|i| !bits[*i] && !bits[*i + 1]).unwrap();
            for offset in [0, missing * 65536 + 2048, 4096, file.len() - 8192] {
                let now = Instant::now();
                let read = preview.read(offset as u64, 8192).unwrap();
                assert!(read == file[offset..offset + 8192]);
                eprintln!("Preview offset {offset} in {:?}", now.elapsed());
            }
            assert!(have()[missing] && have().count_ones() < bits.len());
            preview.close();
            checked = true;
            cancel.cancel();
        },
        |_, _| {},
    );
    assert_eq!(result.unwrap_err(), crate::DOWNLOAD_CANCELLED);
    assert!(checked);
    let part = fs::read_dir(old.join("shared"))
        .unwrap()
        .flatten()
        .find(|f| f.path().extension().is_some_and(|x| x == "nova-part"))
        .unwrap()
        .path();
    let target = crate::TransferTarget::Queued(item.id);
    let dest = new.join("shared").join(part.file_name().unwrap());
    // With no running swarm, reverify a saved piece from the partial.
    let paused = reader.contents(&hit, Some(&member)).unwrap();
    assert!(paused.read(0, 8192).unwrap() == file[..8192]);
    paused.close();
    let change = crate::TransferChange::SetLocation(new.clone());
    fs::write(&dest, b"collision").unwrap();
    assert!(reader.change_transfer(&target, &change).is_err());
    assert!(part.exists() && fs::read(&dest).unwrap() == b"collision");
    fs::remove_file(&dest).unwrap();
    reader.change_transfer(&target, &change).unwrap();
    assert!(!part.exists() && dest.exists());
    drop(reader);
    sender.ratelimits.set_upload_bps(None);
    let reader = node(&dir, vec![origin.peer]);
    let resumed = reader.queued().unwrap().remove(0);
    assert_eq!(resumed.folder.as_ref(), Some(&new));
    let cancel = DownloadCancel::new();
    let paths = reader
        .download_queued(&resumed, &cancel, |_, _| Ok(Turn::new(0, cancel.child_token())), |_| {}, |_, _| {})
        .unwrap();
    assert!(!dest.exists());
    assert!(fs::read(&paths[0]).unwrap() == file);
    assert_eq!(fs::read(new.join("shared/movie.mkv")).unwrap(), b"unrelated");
}

#[test]
fn interactive_torrent_waits_for_a_missing_piece_until_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(&dir.path().join("reader"), vec![]);
    let input = dir.path().join("input");
    fs::write(&input, bytes(1, 100_000)).unwrap();
    let path = dir.path().join("one.torrent");
    crate::Torrent::create(&input, &path, &[], false).unwrap();
    let hit = add(&node, &path);
    node.set_extension(BITTORRENT, false).unwrap();
    let item = crate::Queued::new(&hit, &[], Some(&dir.path().join("out")));
    let cancel = DownloadCancel::new();
    let err = node
        .download_queued_with_retry(
            &item,
            &cancel,
            true,
            |_, _| Ok(Turn::new(0, cancel.child_token())),
            |p| {
                if p.via == crate::WAITING {
                    assert_eq!(p.blocks.unwrap().unavailable(), &[0]);
                    cancel.cancel();
                }
            },
            |_, _| panic!("missing piece was saved"),
        )
        .unwrap_err();
    assert_eq!(err, crate::DOWNLOAD_CANCELLED);
}
