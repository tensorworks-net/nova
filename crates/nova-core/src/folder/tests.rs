use super::*;
use crate::{bencode, protocol, replication::Policy, IndexKeys, Nova, Secret, BITTORRENT};
use bencode::Value as Ben;
use sha1::{Digest, Sha1};
use std::net::{Ipv4Addr, SocketAddr};

fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn body(seed: u8, size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 31 + i / 253) % 251) as u8 ^ seed).collect()
}

fn write(dir: &Path, files: &[(&str, Vec<u8>)]) {
    for (path, data) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
}

fn sample() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("a.txt", body(1, 1000)),
        ("disc 1/Overture.flac", body(2, 300_000)),
        ("disc 1/art/cover.png", body(3, 5000)),
        ("disc 2/Finale.flac", body(4, 90_000)),
        ("empty", vec![]),
    ]
}

fn fields(value: serde_json::Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn check(dir: &Path, files: &[(&str, Vec<u8>)]) {
    for (path, data) in files {
        assert!(fs::read(dir.join(path)).unwrap() == *data, "{path}");
    }
}

/// A v1 torrent, with padding that aligns every file when asked for.
fn torrent(name: &str, files: &[(&str, Vec<u8>)], unit: usize, pad: bool) -> Vec<u8> {
    let text = |s: &str| Ben::Bytes(s.as_bytes().to_vec());
    let dict = |items: Vec<(&str, Ben)>| Ben::Dict(items.into_iter().map(|(k, v)| (k.into(), v)).collect());
    let mut list = vec![];
    let mut data = vec![];
    for (path, bytes) in files.iter().rev() {
        let parts = Ben::List(path.split('/').map(text).collect());
        list.push(dict(vec![("length", Ben::Int(bytes.len() as i64)), ("path", parts)]));
        data.extend_from_slice(bytes);
        let gap = data.len().next_multiple_of(unit) - data.len();
        if pad && gap > 0 {
            let parts = Ben::List(vec![text(".pad"), text(&gap.to_string())]);
            list.push(dict(vec![("attr", text("p")), ("length", Ben::Int(gap as i64)), ("path", parts)]));
            data.resize(data.len() + gap, 0);
        }
    }
    let pieces = data.chunks(unit).flat_map(|c| Sha1::digest(c).to_vec()).collect();
    let info = dict(vec![
        ("files", Ben::List(list)),
        ("name", text(name)),
        ("piece length", Ben::Int(unit as i64)),
        ("pieces", Ben::Bytes(pieces)),
    ]);
    bencode::encode(&dict(vec![("info", info)]))
}

#[test]
fn a_folder_is_one_entry_that_followers_can_browse_and_take_apart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let album = root.join("Album");
    write(&album, &sample());
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc", album.join("link")).unwrap();
    let owner = Nova::open(root.join("owner")).unwrap();
    owner.generate_key("K", None).unwrap();
    let id = owner.create_index("Music").unwrap().id;
    let added = owner.add_files(&id, &[album], &fields(serde_json::json!({"artist": "Kelvin"}))).unwrap();
    assert_eq!((added.added, added.linked, added.skipped), (1, 0, usize::from(cfg!(unix))));
    let hit = owner.file(&id, 1).unwrap();
    assert_eq!((hit.file.name.as_str(), hit.file.size, hit.file.files.as_ref().unwrap().count), ("Album", 396_000, 5));
    let paths: Vec<_> = owner.folder_files(&hit).unwrap().into_iter().map(|f| f.path).collect();
    assert_eq!(paths, sample().iter().map(|f| f.0).collect::<Vec<_>>());

    let first = owner.publish(&id, "K", None).unwrap();
    let directory = protocol::catalog(&owner.files, &first.id).unwrap().0;
    // One range for the list and one for each file with contents.
    assert_eq!((directory.metadata.count, directory.content.count, directory.external_only), (1, 1 + 4, 0));

    // Fields change the entry only.
    owner.set_fields(&id, 1, fields(serde_json::json!({"artist": "Kelvin", "rating": 5}))).unwrap();
    let v = owner.publish(&id, "K", None).unwrap();
    let next = protocol::catalog(&owner.files, &v.id).unwrap().0;
    assert_eq!(next.content, directory.content);
    assert_ne!(next.metadata, directory.metadata);

    // A storage volunteer keeps the list and every file.
    let server = owner.serve_direct().unwrap();
    let mut volunteer = Nova::open(root.join("volunteer")).unwrap();
    volunteer.set_peers(vec![local(server.port)]);
    volunteer.fetch_light(&v.id, Some(&v.signer)).unwrap();
    let status = volunteer.replicate(&v.index_id, Policy { budget: None, ..Default::default() }).unwrap();
    assert_eq!((status.failed, status.chunks_held), (0, 5), "{status:?}");
    drop((server, owner));
    let server = volunteer.serve_direct().unwrap();

    for light in [true, false] {
        let mut reader = Nova::open(root.join(format!("reader-{light}"))).unwrap();
        reader.set_peers(vec![local(server.port)]);
        if light {
            reader.fetch_light(&v.id, Some(&v.signer)).unwrap();
        } else {
            reader.fetch(&v.id, Some(&v.signer), |_, _| {}).unwrap();
            // A file's name finds its folder.
            for query in ["overture", "cover.png", "kelvin", "artist:kelvin", "rating:5 finale"] {
                let found = reader.search(None, query, 10, 0).unwrap().hits;
                assert_eq!(found.len(), 1, "{query}");
                assert!(found[0].file.is_folder());
            }
        }
        let hit = reader.file(&v.index_id, 1).unwrap();
        assert_eq!(hit.file.fields["rating"], 5);
        let out = root.join(format!("out-{light}"));
        let none = reader.download(&hit, &["disc".into()], Some(&out), |_| {}).unwrap_err();
        assert!(none.contains("is not in Album"), "{none}");
        assert!(!out.exists());
        let some = reader.download(&hit, &["disc 1".into(), "empty".into()], Some(&out), |_| {}).unwrap();
        assert_eq!(some.len(), 3);
        check(&out.join("Album"), &sample()[1..3]);
        assert!(!out.join("Album/a.txt").exists());
        assert_eq!(reader.download_paths(std::slice::from_ref(&hit)).unwrap(), [None]);
        let mut fetched = 0;
        let all = reader.download(&hit, &[], Some(&out), |p| fetched = fetched.max(p.position)).unwrap();
        assert_eq!((all.len(), fetched), (5, 4), "finished files are not fetched or copied again");
        check(&out.join("Album"), &sample());
        assert_eq!(fs::read_dir(out.join("Album/disc 1")).unwrap().count(), 2);
        assert_eq!(reader.download_paths(&[hit]).unwrap(), [Some(out.join("Album"))]);
    }
}

#[test]
fn incremental_publishing_matches_a_fresh_build() {
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path().join("node")).unwrap();
    node.generate_key("K", None).unwrap();
    let id = node.create_index("Files").unwrap().id;
    let path = crate::local_index(&node.dir, &id).unwrap();
    let publish = || {
        let v = node.publish(&id, "K", None).unwrap();
        let c = crate::index::open_rw(&path).unwrap();
        c.execute("DELETE FROM meta WHERE key='checkpoint'", []).unwrap();
        let fresh = protocol::publish(&node.files, &path).unwrap();
        assert_eq!(v.directory, hex::encode(fresh.0));
        protocol::catalog(&node.files, &v.id).unwrap().0.content.count
    };
    let shared = tmp.path().join("a.txt");
    fs::write(&shared, body(1, 1000)).unwrap();
    node.add_files(&id, &[shared], &Map::new()).unwrap();
    assert_eq!(publish(), 1);
    for name in ["One", "Two"] {
        write(&tmp.path().join(name), &sample());
        node.add_files(&id, &[tmp.path().join(name)], &Map::new()).unwrap();
        assert_eq!(publish(), 5, "identical folders share their list and files");
    }
    for (file, left) in [(1, 5), (2, 5), (3, 0)] {
        node.remove_file(&id, file).unwrap();
        assert_eq!(publish(), left);
    }
}

#[test]
fn private_and_encrypted_folders_reveal_no_names() {
    let tmp = tempfile::tempdir().unwrap();
    let album = tmp.path().join("Album");
    write(&album, &sample());
    let owner = Nova::open(tmp.path().join("owner")).unwrap();
    owner.generate_key("K", None).unwrap();
    let keys = IndexKeys { peering: Some(Secret::generate()), encryption: Some(Secret::generate()) };
    let id = owner.create_private_index("Music", &keys).unwrap().id;
    owner.add_files(&id, &[album], &Map::new()).unwrap();
    let v = owner.publish(&id, "K", None).unwrap();
    let server = owner.serve_direct().unwrap();
    let store = &owner.of(&id).files;
    for file in fs::read_dir(store.base().join("files")).unwrap() {
        let data = fs::read(file.unwrap().path()).unwrap();
        assert!(!data.windows(8).any(|w| w == b"Overture" || w == b"overture"));
    }
    let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
    reader.set_peers(vec![local(server.port)]);
    reader.fetch(&owner.invite(&id, true).unwrap(), Some(&v.signer), |_, _| {}).unwrap();
    let hit = reader.search(None, "overture", 10, 0).unwrap().hits.remove(0);
    let out = tmp.path().join("out");
    reader.download(&hit, &["disc 1/art".into()], Some(&out), |_| {}).unwrap();
    check(&out.join("Album"), &sample()[2..3]);
    let mut vault = Nova::open(tmp.path().join("vault")).unwrap();
    vault.set_peers(vec![local(server.port)]);
    vault.fetch_light(&owner.invite(&id, false).unwrap(), Some(&v.signer)).unwrap();
    let sealed = vault.of(&v.index_id);
    let source = &mut sealed.fetcher();
    assert_eq!(open(&sealed.files, source, &Reader::Sealed, &hit.file).unwrap_err(), NO_KEY);
    // A key must not be skipped, nor a plain list accepted in its place.
    assert!(open(&sealed.files, source, &Reader::Plain, &hit.file).is_err());
}

#[test]
fn files_in_one_piece_need_only_one_peer_request() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let source = dir.join("source");
    let files = [("a", body(1, 300)), ("b", body(2, 500)), ("c", body(3, 400))];
    write(&source, &files);
    let path = dir.join("tiny.torrent");
    fs::write(&path, torrent("Tiny", &files, 65536, false)).unwrap();
    let open = |name| {
        let node = Nova::open(dir.join(name)).unwrap();
        node.set_extension(BITTORRENT, true).unwrap();
        let id = node.create_index("Tiny").unwrap().id;
        node.import_torrents(&id, std::slice::from_ref(&path), &Map::new()).unwrap();
        let hit = node.file(&id, 1).unwrap();
        (node, hit)
    };
    let (seed, hit) = open("seed");
    seed.seed_existing(&hit, &source).unwrap();
    let server = seed.serve_direct().unwrap();
    let (mut reader, hit) = open("reader");
    reader.set_extension(BITTORRENT, false).unwrap();
    reader.set_peers(vec![local(server.port)]);
    let out = dir.join("out");
    reader
        .download_cancellable(
            &hit,
            &[],
            Some(&out),
            &crate::DownloadCancel::new(),
            |_| {},
            |_, _| {
                // Losing the only copy after the first file must not force another fetch.
                if source.exists() {
                    fs::remove_dir_all(&source).unwrap();
                }
            },
        )
        .unwrap();
    check(&out.join("Tiny"), &files);
}

#[test]
fn equivalent_torrents_join_folders_in_either_order() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let album = root.join("Local name");
    write(&album, &sample());
    for (case, pad, native_first) in [(0, false, true), (1, true, false), (2, true, true)] {
        let node = Nova::open(root.join(format!("node{case}"))).unwrap();
        node.generate_key("K", None).unwrap();
        node.set_extension(BITTORRENT, true).unwrap();
        let id = node.create_index("Music").unwrap().id;
        let file = root.join("album.torrent");
        fs::write(&file, torrent("Album", &sample(), 65536, pad)).unwrap();
        let mine = fields(serde_json::json!({"genre": "ambient"}));
        let native = || node.add_files(&id, std::slice::from_ref(&album), &mine).unwrap();
        let foreign = || node.import_torrents(&id, std::slice::from_ref(&file), &Map::new()).unwrap();
        let results = if native_first { [native(), foreign()] } else { [foreign(), native()] };
        assert_eq!(results.map(|r| (r.added, r.linked)), [(1, 0), (0, 1)]);
        let hit = node.file(&id, 1).unwrap();
        assert_eq!(hit.file.fields["genre"], "ambient");
        assert_eq!(hit.file.fields["infohash"].as_str().unwrap().len(), 40);
        assert!(hit.file.source.is_some() && node.file(&id, 2).is_err());
        let files = node.folder_files(&hit).unwrap();
        assert!(files.iter().all(|f| f.root.is_some() && f.file.is_some()));
        let v = node.publish(&id, "K", None).unwrap();
        assert_eq!(protocol::catalog(&node.files, &v.id).unwrap().0.external_only, 0);

        // Peers that only know the torrent rebuild its pieces from the native files.
        let other = Nova::open(root.join(format!("other{case}"))).unwrap();
        other.set_extension(BITTORRENT, true).unwrap();
        let theirs = other.create_index("Torrents").unwrap().id;
        other.import_torrents(&theirs, std::slice::from_ref(&file), &Map::new()).unwrap();
        other.set_extension(BITTORRENT, false).unwrap();
        let server = node.serve_direct().unwrap();
        let mut other = Nova::open(root.join(format!("other{case}"))).unwrap();
        other.set_peers(vec![local(server.port)]);
        let out = root.join(format!("out{case}"));
        let mut via = vec![];
        other.download(&other.file(&theirs, 1).unwrap(), &[], Some(&out), |p| via.push(p.via)).unwrap();
        check(&out.join("Album"), &sample());
        assert!(via.iter().all(|v| *v == "Nova pieces"));

        // Different bytes with the same names and sizes stay separate.
        let mut changed = sample();
        changed[3].1[70_000] ^= 1;
        fs::write(&file, torrent("Album", &changed, 65536, pad)).unwrap();
        assert_eq!(foreign().added, 1);
        node.remove_file(&id, 1).unwrap();
        assert_eq!(native().added, 1);
    }
}

#[test]
fn torrents_of_another_index_are_added_and_published() {
    let tmp = tempfile::tempdir().unwrap();
    let owner = Nova::open(tmp.path().join("owner")).unwrap();
    owner.generate_key("K", None).unwrap();
    owner.set_extension(BITTORRENT, true).unwrap();
    let music = owner.create_index("Music").unwrap().id;
    let file = tmp.path().join("album.torrent");
    fs::write(&file, torrent("Album", &sample(), 65536, false)).unwrap();
    owner.import_torrents(&music, &[file], &Map::new()).unwrap();
    let head = owner.publish(&music, "K", None).unwrap();
    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
    reader.generate_key("K", None).unwrap();
    reader.set_peers(vec![local(server.port)]);
    reader.fetch(&head.id, Some(&head.signer), |_, _| {}).unwrap();
    let hit = reader.file(&head.index_id, 1).unwrap();
    let files = reader.folder_files(&hit).unwrap();
    let nested = files.iter().find(|f| f.path.contains('/')).unwrap();
    let (whole, single) = (reader.create_index("Whole").unwrap().id, reader.create_index("Single").unwrap().id);
    reader.add_entry(&whole, &hit, None).unwrap();
    reader.add_entry(&single, &hit, Some(&nested.path)).unwrap();
    assert!(reader.add_entry(&single, &hit, Some(nested.split().0)).unwrap_err().contains("torrent"));
    assert_eq!(reader.file(&single, 1).unwrap().file.size, nested.size);
    for id in [&whole, &single] {
        let version = reader.publish(id, "K", None).unwrap();
        assert_eq!(protocol::catalog(&reader.files, &version.id).unwrap().0.external_only, 0);
    }
}

#[test]
fn hostile_lists_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let store = FileStore::open(&tmp.path().join("files")).unwrap();
    let file =
        |path: &str| FolderFile { file: None, path: path.into(), root: Some(vec![7; 32].into()), size: 5, plain: None };
    let open_list = |files: &[FolderFile], change: &dyn Fn(&mut FileEntry)| {
        let data = serde_ipld_dagcbor::to_vec(files).unwrap();
        let (root, size) = store.import_bytes(&data).unwrap();
        let folder =
            Folder { count: files.len() as u64, size, root: hex::encode(root), plain: None, words: String::new() };
        let mut entry =
            FileEntry { size: files.iter().map(|f| f.size).sum(), files: Some(folder), ..Default::default() };
        change(&mut entry);
        open(&store, &mut store.clone(), &Reader::Plain, &entry)
    };
    let keep = |_: &mut FileEntry| {};
    assert!(open_list(&[file("a"), file("b/c")], &keep).is_ok());
    for bad in ["", "/a", "a/", "a//b", "..", "a/../../b", "./a", "a\0", &"x".repeat(4097)] {
        assert!(open_list(&[file(bad)], &keep).is_err(), "{bad:?}");
    }
    assert!(open_list(&[], &keep).is_err());
    assert!(open_list(&[file("b"), file("a")], &keep).is_err());
    assert!(open_list(&[file("a"), file("a")], &keep).is_err());
    let odd = |change: &dyn Fn(&mut FolderFile)| {
        let mut f = file("a");
        change(&mut f);
        open_list(&[f], &keep).is_err()
    };
    assert!(odd(&|f| f.root = None));
    assert!(odd(&|f| f.root = Some(vec![7; 31].into())));
    assert!(odd(&|f| f.file = Some(0)), "a torrent index without a torrent");
    assert!(odd(&|f| f.plain = Some(vec![7; 32].into())));
    assert!(odd(&|f| f.size = MAX_FILE_SIZE + 1));
    let list = [file("a")];
    assert!(open_list(&list, &|e| e.size += 1).is_err());
    assert!(open_list(&list, &|e| e.files.as_mut().unwrap().count = 2).is_err());
    assert!(open_list(&list, &|e| e.files.as_mut().unwrap().count = u64::MAX).is_err());
    assert!(open_list(&list, &|e| e.files.as_mut().unwrap().size += 1).is_err());
    assert!(open_list(&list, &|e| e.files.as_mut().unwrap().plain = Some("07".repeat(32))).is_err());
    // A huge declared length cannot reserve memory.
    let (root, size) = store.import_bytes(&[0x9b, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff]).unwrap();
    let folder = Folder { count: 1, size, root: hex::encode(root), plain: None, words: String::new() };
    let entry = FileEntry { size: 5, files: Some(folder), ..Default::default() };
    assert!(open(&store, &mut store.clone(), &Reader::Plain, &entry).is_err());

    let many: Vec<_> = (0..20_000).map(|i| file(&format!("{i:06}"))).collect();
    let list = words(&many);
    assert!(list.len() <= MAX_WORDS && list.len() > MAX_WORDS - 16);
}

#[test]
fn hostile_torrent_paths_stay_inside_the_download_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let store = FileStore::open(&tmp.path().join("files")).unwrap();
    let import = |paths: &[&'static str]| {
        let files: Vec<_> = paths.iter().map(|p| (*p, body(1, 10))).collect();
        let (_, list) = torrent::import(&store, &torrent("x", &files, 16384, false), &Map::new()).unwrap();
        save(&store, &Reader::Plain, &list).map(|_| list.into_iter().map(|f| f.path).collect::<Vec<_>>())
    };
    assert_eq!(import(&["./a//b", "c"]).unwrap(), ["a/b", "c"]);
    for bad in [&["../../etc/passwd", "a"][..], &["a", "./a"], &["", "a"]] {
        assert!(import(bad).is_err(), "{bad:?}");
    }
    let member = FolderFile { file: None, path: "a\\..\\..\\b.exe".into(), root: None, size: 1, plain: None };
    assert_eq!(FileEntry::default().member(&member).name, member.path);
}

#[test]
fn fork_torrent_folder_can_publish_offline_without_the_payload() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("tiny.torrent");
    let files = [("a", body(1, 300)), ("b", body(2, 500))];
    fs::write(&path, torrent("Tiny", &files, 65536, false)).unwrap();
    let owner = Nova::open(dir.join("owner")).unwrap();
    owner.set_extension(BITTORRENT, true).unwrap();
    owner.generate_key("owner", None).unwrap();
    let id = owner.create_index("Tiny").unwrap().id;
    owner.import_torrents(&id, &[path], &Map::new()).unwrap();
    let v = owner.publish(&id, "owner", None).unwrap();
    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(dir.join("reader")).unwrap();
    reader.set_peers(vec![local(server.port)]);
    reader.fetch_light(&v.id, Some(&v.signer)).unwrap();
    let copy = reader.fork_index(&v.index_id, "Mine", crate::KeyLock::Keystore).unwrap();
    reader.set_peers(vec![]);
    drop(server);
    let hit = reader.file(&copy.id, 1).unwrap();
    assert_eq!(reader.folder_files(&hit).unwrap().len(), 2);
    let signer = reader.keys().unwrap().remove(0);
    assert_eq!(reader.publish(&copy.id, &signer.name, None).unwrap().count, 1);
}
