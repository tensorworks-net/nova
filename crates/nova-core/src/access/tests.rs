use super::*;
use crate::{
    net::{Endpoint, Fetcher, Server},
    replication::Policy,
    FetchOutcome, SearchMode,
};
use std::net::{Ipv4Addr, SocketAddr};

const NAME: &str = "Quarterly acquisition targets.txt";

struct Peer {
    node: Nova,
    server: Server,
    _dir: tempfile::TempDir,
}

impl Peer {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let server = node.serve_direct().unwrap();
        Self { node, server, _dir: dir }
    }
    fn addr(&self) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, self.server.port).into()
    }
    fn knows(&mut self, peers: &[&Peer]) {
        self.node.set_peers(peers.iter().map(|p| p.addr()).collect());
    }
    fn probe(&self, other: &Peer, root: &Hash) -> bool {
        Fetcher::new(self.node.files.clone(), vec![other.addr().into()]).block(root).is_ok()
    }
}

fn both() -> IndexKeys {
    IndexKeys { peering: Some(Secret::generate()), encryption: Some(Secret::generate()) }
}

fn secret_text() -> Vec<u8> {
    (0..90_000).flat_map(|i| format!("confidential line {i}\n").into_bytes()).collect()
}

fn publish(owner: &Peer, keys: &IndexKeys, text: &[u8]) -> (String, crate::Published) {
    let node = &owner.node;
    if node.keys().unwrap().is_empty() {
        node.generate_key("key", None).unwrap();
    }
    let id = node.create_private_index("Deals", keys).unwrap().id;
    let file = owner._dir.path().join(NAME);
    fs::write(&file, text).unwrap();
    let fields = serde_json::json!({"codename": "nightingale"}).as_object().unwrap().clone();
    node.add_files(&id, std::slice::from_ref(&file), &fields).unwrap();
    fs::remove_file(file).unwrap();
    let version = node.publish(&id, "key", None).unwrap();
    (id, version)
}

fn follow(peer: &Peer, invite: &str, light: bool) -> Result<String, String> {
    let run = |approved: Option<&str>| {
        if light {
            peer.node.fetch_light(invite, approved)
        } else {
            peer.node.fetch(invite, approved, |_, _| {})
        }
    };
    let signer = match run(None)? {
        FetchOutcome::NeedsTrust { signer, .. } => signer,
        FetchOutcome::Done { index } => return Ok(index.index_id),
    };
    match run(Some(&signer))? {
        FetchOutcome::Done { index } => Ok(index.index_id),
        FetchOutcome::NeedsTrust { .. } => Err("Still untrusted".into()),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn stored(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = vec![];
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(stored(&path));
        } else if path.extension().is_none_or(|x| x != "sqlite") {
            out.push((path.clone(), fs::read(path).unwrap()));
        }
    }
    out
}

#[test]
fn records_and_files_are_sealed_deterministically() {
    let cipher = Cipher::new(&Secret::generate());
    let other = Cipher::new(&Secret::generate());
    for len in [0, 1, 251, 252, 253, 5000] {
        let data = vec![7; len];
        let sealed = cipher.seal(&data).unwrap();
        assert_eq!(sealed, cipher.seal(&data).unwrap());
        assert_eq!((sealed.len() - NONCE - 16) % PAD, 0);
        assert_eq!(cipher.open(&sealed).unwrap(), data);
        assert!(other.open(&sealed).is_err());
        let mut bad = sealed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(cipher.open(&bad).is_err());
    }
    assert!(cipher.open(b"short").is_err());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    for len in [0, 1, RANGE_BYTES as usize, 2 * RANGE_BYTES as usize + 77] {
        // Equal ranges at different offsets need distinct keystreams.
        let data = vec![0u8; len];
        fs::write(&path, &data).unwrap();
        let mut sealed = vec![];
        let plain = cipher.seal_file(&path, &mut sealed).unwrap();
        assert_eq!((plain, sealed.len()), (crate::files::hash_bytes(&data), len));
        if len > RANGE_BYTES as usize {
            assert_ne!(sealed[..1024], sealed[RANGE_BYTES as usize..][..1024]);
        }
        let mut out = vec![];
        cipher.open_file(&plain, sealed.as_slice(), &mut out).unwrap();
        assert_eq!(out, data);
        // A single byte can decrypt to the same value under another key.
        if len > 1 {
            assert!(other.open_file(&plain, sealed.as_slice(), &mut vec![]).is_err());
            sealed[len / 2] ^= 1;
            assert!(cipher.open_file(&plain, sealed.as_slice(), &mut vec![]).is_err());
        }
    }
}

#[test]
fn invites_round_trip_and_notice_damage() {
    let keys = both();
    for keys in [
        keys.clone(),
        IndexKeys { encryption: None, ..keys.clone() },
        IndexKeys { peering: None, ..keys.clone() },
        IndexKeys::default(),
    ] {
        let text = Invite { version: [9; 32], keys: keys.clone() }.text();
        let parsed = Invite::parse(&format!(" {}\n", text.as_str())).unwrap();
        assert_eq!((parsed.version, parsed.keys), ([9; 32], keys));
        assert!(Invite::parse(&text[..text.len() - 1]).is_err());
        let mut typo = text.to_string();
        typo.replace_range(20..21, if &text[20..21] == "a" { "b" } else { "a" });
        assert!(Invite::parse(&typo).is_err());
    }
    let id = hex::encode([9; 32]);
    for address in [crate::url(&id, None), crate::url(&id, Some(12)), format!(" {}\n", crate::url(&id, Some(1)))] {
        let parsed = Invite::parse(&address).unwrap();
        assert_eq!((parsed.version, parsed.keys), ([9; 32], IndexKeys::default()));
    }
    assert_eq!(crate::parse_url(&crate::url(&id.to_uppercase(), Some(12))), Some((id.clone(), Some(12))));
    for bad in [
        format!("nova:index:{id}/entry/"),
        format!("nova:index:{id}/entry/1/2"),
        format!("nova:version:{id}"),
        "nova:index:12".into(),
    ] {
        assert!(Invite::parse(&bad).is_err(), "{bad}");
    }
    let peering = keys.peering_text().unwrap();
    assert_eq!(IndexKeys::parse_peering(&peering).ok(), keys.peering);
    assert!(IndexKeys::parse_encryption(&peering).is_err(), "the two kinds of key cannot be mixed up");
    assert!(IndexKeys::parse_peering("hunter2").is_err());
    assert!(!format!("{keys:?}").contains(&hex::encode(keys.peering.as_ref().unwrap().bytes())));
}

#[test]
fn outsiders_cannot_fetch_or_detect_private_objects() {
    let owner = Peer::new();
    let keys = IndexKeys { encryption: None, ..both() };
    let text = secret_text();
    let (id, version) = publish(&owner, &keys, &text);
    let access = owner.node.index_access(&id).unwrap();
    assert_eq!((access.peered, access.encrypted, access.readable), (true, false, true));

    let mut outsider = Peer::new();
    outsider.knows(&[&owner]);
    let realm = owner.node.of(&id);
    let objects: Vec<Hash> = fs::read_dir(realm.dir.join("files"))
        .unwrap()
        .flatten()
        .filter_map(|e| parse_hash(e.file_name().to_str()?))
        .collect();
    assert!(objects.len() >= 5);
    for root in &objects {
        assert!(!outsider.probe(&owner, root));
        assert!(!owner.node.files.has(root), "nothing private reaches the public store");
    }
    assert!(outsider.node.fetch_light(&version.id, None).is_err());
    let wrong = Invite { version: parse_hash(&version.id).unwrap(), keys: IndexKeys { encryption: None, ..both() } };
    assert!(outsider.node.fetch_light(&wrong.text(), None).is_err());
    assert!(realm_dirs(&outsider.node.profile).is_empty(), "a failed invite leaves nothing behind");

    let token = parse_hash(&crate::sync::topic(&version.id)).unwrap();
    let mut fetch = Fetcher::new(outsider.node.files.clone(), vec![]);
    let head = crate::protocol::encode(&"head").unwrap();
    assert!(fetch.rpc(owner.addr().into(), &token, &head).is_err());

    let mut member = Peer::new();
    member.knows(&[&outsider, &owner]);
    let invite = owner.node.invite(&id, true).unwrap();
    let followed = follow(&member, &invite, false).unwrap();
    assert_eq!(followed, version.index_id);
    let hit = member.node.search(Some(&followed), "quarterly", 10, 0).unwrap().hits.remove(0);
    let out = tempfile::tempdir().unwrap();
    let saved = member.node.download(&hit, &[], Some(out.path()), |_| {}).unwrap();
    assert_eq!(fs::read(&saved[0]).unwrap(), text);

    let file = owner._dir.path().join("copy.txt");
    fs::write(&file, &text).unwrap();
    let open = owner.node.create_index("Open").unwrap().id;
    owner.node.add_files(&open, &[file], &Default::default()).unwrap();
    owner.node.publish(&open, "key", None).unwrap();
    let root = crate::files::hash_bytes(&text);
    let mut fetch = Fetcher::new(outsider.node.files.clone(), vec![owner.addr().into()]);
    assert!(fetch.chunk(&root, text.len() as u64, 0).is_ok());
    let (directory, _) = crate::protocol::catalog(&realm.files, &version.id).unwrap();
    for private in [&version.id, &version.directory, &hex::encode(&directory.metadata.root)] {
        assert!(!owner.node.files.has(&parse_hash(private).unwrap()));
    }
    let shared = objects.iter().filter(|o| owner.node.files.has(o)).count();
    assert_eq!(shared, 6, "schema, file, one branch and three leaves");
    for o in &objects {
        assert_eq!(outsider.probe(&owner, o), owner.node.files.has(o) && *o != root);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(owner.node.files.path(&root)).unwrap().nlink(), 2, "stored once on disk");
    }
}

#[test]
fn storage_peers_keep_and_serve_what_they_cannot_read() {
    let mut owner = Peer::new();
    let text = secret_text();
    let (id, version) = publish(&owner, &both(), &text);
    let reader_invite = owner.node.invite(&id, true).unwrap();
    let storage_invite = owner.node.invite(&id, false).unwrap();

    let mut vault = Peer::new();
    vault.knows(&[&owner]);
    let e = follow(&vault, &storage_invite, false).unwrap_err();
    assert!(e.contains("encrypted"), "{e}");
    let FetchOutcome::NeedsTrust { signer, .. } = vault.node.follow_for_replication(&storage_invite, None).unwrap()
    else {
        panic!()
    };
    let FetchOutcome::Done { index } = vault.node.follow_for_replication(&storage_invite, Some(&signer)).unwrap()
    else {
        panic!()
    };
    assert_eq!(index.name, "Deals", "the name stays readable");
    let dataset = index.index_id;
    let access = vault.node.index_access(&dataset).unwrap();
    assert_eq!((access.peered, access.encrypted, access.readable), (true, true, false));
    let exact = crate::version_url(&version.id, 1);
    assert_eq!(vault.node.resolve_url(&exact).unwrap_err(), NO_KEY);
    assert_eq!(owner.node.resolve_url(&exact).unwrap().unwrap().file.name, NAME);
    let drive = tempfile::tempdir().unwrap();
    let location = crate::replication::PreservationLocation { path: drive.path().to_owned(), limit: None };
    vault.node.set_preservation_locations(&[location]).unwrap();
    let status = vault.node.replicate(&dataset, Policy::default()).unwrap();
    let usage = vault.node.preservation_usage().unwrap()[0].used.unwrap();
    assert!(usage > 0);
    let local = vault.node.of(&dataset).dir.join("replicas").join(&dataset);
    assert!(fs::read_dir(&local).unwrap().flatten().all(|e| e.file_name().len() < 64));
    let next = tempfile::tempdir().unwrap();
    vault
        .node
        .set_preservation_locations(&[crate::replication::PreservationLocation {
            path: next.path().to_owned(),
            limit: None,
        }])
        .unwrap();
    assert_eq!(vault.node.preservation_usage().unwrap()[0].used, Some(usage));
    assert_eq!(fs::read_dir(drive.path()).unwrap().count(), 0);
    assert_eq!((status.failed, status.metadata_held, status.chunks_held), (0, 1, 3));
    assert_eq!(vault.node.replication_status().unwrap().datasets.len(), 1);

    assert!(vault.node.search_mode(Some(&dataset), "", 10, 0, SearchMode::Verify).is_err());
    assert!(vault.node.search(None, "", 10, 0).unwrap().complete);
    assert!(vault.node.index_keys(&dataset).unwrap().encryption.is_none());
    assert!(vault.node.invite(&dataset, true).is_err());
    for peer in [&owner, &vault] {
        for (path, bytes) in stored(&peer.node.profile) {
            for needle in [NAME.as_bytes(), b"nightingale", b"confidential line"] {
                assert!(!contains(&bytes, needle), "{} holds plaintext", path.display());
            }
        }
    }

    let (id_before, server) = (owner.addr(), std::mem::replace(&mut owner.server, vault.node.serve_direct().unwrap()));
    drop(server);
    assert_ne!(owner.addr(), id_before);
    let mut reader = Peer::new();
    reader.knows(&[&vault]);
    follow(&reader, &reader_invite, false).unwrap();
    assert_eq!(reader.node.resolve_url(&exact).unwrap().unwrap().file.name, NAME);
    let page = reader.node.search_mode(Some(&dataset), "codename:nightingale", 10, 0, SearchMode::Distributed).unwrap();
    assert!(page.complete);
    assert_eq!(page.hits[0].file.name, NAME);
    let out = tempfile::tempdir().unwrap();
    let saved = reader.node.download(&page.hits[0], &[], Some(out.path()), |_| {}).unwrap();
    assert_eq!(fs::read(&saved[0]).unwrap(), text);

    let mut light = Peer::new();
    light.knows(&[&vault]);
    follow(&light, &reader_invite, true).unwrap();
    let page = light.node.search_mode(Some(&dataset), "quarterly", 10, 0, SearchMode::Distributed).unwrap();
    assert_eq!((page.hits.len(), page.coverage[0].peer_evaluated), (1, 0));
    assert_eq!(version.index_id, dataset);

    let realm = owner.node.of(&id);
    fs::remove_dir_all(realm.dir.join(KEYS)).unwrap();
    assert!(owner.node.publish(&id, "key", None).is_err());
    let file = owner._dir.path().join("late.txt");
    fs::write(&file, "late").unwrap();
    assert!(owner.node.add_files(&id, std::slice::from_ref(&file), &Default::default()).is_err());
    let key = Invite::parse(&reader_invite).unwrap().keys.encryption.unwrap();
    let path = key_path(&realm.dir, &key.encryption_mark());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "damaged").unwrap();
    follow(&owner, &reader_invite, true).unwrap();
    owner.node.add_files(&id, &[file], &Default::default()).unwrap();
    owner.node.publish(&id, "key", None).unwrap();
}

#[test]
fn encryption_works_without_a_peering_key() {
    let owner = Peer::new();
    let (id, version) = publish(&owner, &IndexKeys { peering: None, ..both() }, b"open to store, closed to read");
    let mut other = Peer::new();
    other.knows(&[&owner]);
    let dataset = follow(&other, &version.id, true).unwrap();
    assert!(!other.node.index_access(&dataset).unwrap().readable);
    let wrong = Invite { version: parse_hash(&version.id).unwrap(), keys: IndexKeys { peering: None, ..both() } };
    assert!(follow(&other, &wrong.text(), false).unwrap_err().contains("different index"));
    follow(&other, &owner.node.invite(&id, true).unwrap(), false).unwrap();
    assert!(other.node.index_access(&dataset).unwrap().readable);
    assert_eq!(other.node.search(Some(&dataset), "", 10, 0).unwrap().hits.len(), 1);

    let before = owner.node.search(Some(&id), "", 10, 0).unwrap().hits[0].file.clone();
    let file = owner._dir.path().join("second.txt");
    fs::write(&file, "second").unwrap();
    owner.node.add_files(&id, &[file], &Default::default()).unwrap();
    let next = owner.node.publish(&id, "key", None).unwrap();
    let old = crate::protocol::catalog(&owner.node.files, &version.id).unwrap().0;
    let new = crate::protocol::catalog(&owner.node.files, &next.id).unwrap().0;
    assert_eq!((old.schema, new.metadata.count), (new.schema, 2));
    assert_eq!(owner.node.file(&id, before.id).unwrap().file, before);
}

#[test]
fn versions_cannot_drop_or_change_a_key() {
    use crate::index::verify_chain;
    let key = ed25519_dalek::SigningKey::generate(&mut OsRng);
    let marks = Marks { peering: Some([1; 32]), encryption: Some([2; 32]) };
    let first = Manifest::first("Deals", &[3; 32], 1, marks, &key);
    let first_hash = crate::files::hash_bytes(&first.encode());
    let good = Manifest::next(&first, &first_hash, "Deals", &[4; 32], 1, &key).unwrap();
    assert_eq!(good.marks().unwrap(), marks);
    let check = |m: &Manifest| verify_chain(m, &crate::files::hash_bytes(&m.encode()), &mut |_| Ok(first.encode()));
    check(&good).unwrap();
    let mut stripped = good.clone();
    stripped.encryption = None;
    assert!(stripped.verify().is_err());
    for marks in [Marks::default(), Marks { encryption: Some([9; 32]), ..marks }] {
        let mut other = Manifest::first("Deals", &[3; 32], 1, marks, &key);
        other = Manifest::next(&other, &first_hash, "Deals", &[4; 32], 1, &key).unwrap();
        assert!(check(&other).unwrap_err().contains("different peering or encryption keys"));
    }
}

#[test]
fn a_restricted_client_exchanges_data_only_with_key_holders() {
    let keys = IndexKeys { encryption: None, ..both() };
    let mut stranger = Peer::new();
    stranger.node.generate_key("key", None).unwrap();
    let file = stranger._dir.path().join("public.txt");
    fs::write(&file, "public").unwrap();
    let open = stranger.node.create_index("Open").unwrap().id;
    stranger.node.add_files(&open, std::slice::from_ref(&file), &Default::default()).unwrap();
    let version = stranger.node.publish(&open, "key", None).unwrap();

    let mut member = Peer::new();
    member.knows(&[&stranger]);
    follow(&member, &version.id, false).unwrap();
    let (private, _) = publish(&member, &keys, b"team");
    let invite = member.node.invite(&private, true).unwrap();

    let mut me = Peer::new();
    me.node.set_private_peers_only(true).unwrap();
    me.knows(&[&stranger, &member]);
    assert!(follow(&me, &version.id, false).is_err(), "no key yet, so nobody to talk to");
    follow(&me, &invite, false).unwrap();
    me.node = Nova::open(me._dir.path()).unwrap();
    me.knows(&[&stranger]);
    assert!(follow(&me, &version.id, false).is_err());
    me.node = Nova::open(me._dir.path()).unwrap();
    me.knows(&[&stranger, &member]);
    follow(&me, &version.id, false).unwrap();

    let root = parse_hash(&version.id).unwrap();
    stranger.knows(&[&me]);
    let nobody = Peer::new();
    assert!(!nobody.probe(&me, &root));
    assert!(nobody.probe(&member, &root));
    assert!(me.node.set_extension(crate::BITTORRENT, true).is_err());
    me.node.set_private_peers_only(false).unwrap();
    assert!(nobody.probe(&me, &root));
    fs::write(me._dir.path().join("settings.json"), "junk").unwrap();
    assert!(!Peer::new().probe(&me, &root));
}

#[test]
fn identity_and_pinning_survive_private_sessions() {
    let owner = Peer::new();
    let (id, _) = publish(&owner, &both(), b"x");
    let realm = owner.node.of(&id);
    let pinned = Endpoint::from(owner.addr()).pinned(&realm.files).unwrap();
    assert_eq!(pinned.id, Some(owner.server.identity.id()));
    let wrong = Endpoint { id: Some([0; 32]), ..pinned };
    let version = parse_hash(&owner.node.invite(&id, false).unwrap()[12..76]).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let store = FileStore::private(&elsewhere.path().join("files"), realm.files.peering.clone().unwrap()).unwrap();
    assert!(Fetcher::new(store.clone(), vec![wrong]).block(&version).is_err());
    assert!(Fetcher::new(store, vec![pinned]).block(&version).is_ok());
}

#[test]
fn private_indexes_refuse_torrents() {
    let owner = Peer::new();
    owner.node.set_extension(crate::BITTORRENT, true).unwrap();
    for keys in [IndexKeys { encryption: None, ..both() }, IndexKeys { peering: None, ..both() }] {
        let id = owner.node.create_private_index("Private", &keys).unwrap().id;
        let e = owner.node.import_torrents(&id, &["missing.torrent".into()], &Default::default()).unwrap_err();
        assert!(e.contains("cannot hold torrents"), "{e}");
        let source = crate::entry::Source::Torrent(crate::entry::TorrentSource {
            file: Some(0),
            infohash: vec![1; 20].into(),
            trackers: vec![],
            info_root: vec![2; 32].into(),
            info_size: 1,
        });
        let file = crate::index::NewFile {
            root: None,
            source: Some(source),
            ..crate::index::NewFile::native("x", [0; 32], 1, Default::default())
        };
        let node = owner.node.of(&id);
        crate::index::add_files(&crate::local_index(&node.dir, &id).unwrap(), &[file]).unwrap();
        if owner.node.keys().unwrap().is_empty() {
            owner.node.generate_key("key", None).unwrap();
        }
        assert!(owner.node.publish(&id, "key", None).is_err());
    }
}

#[test]
fn one_storage_limit_covers_every_store() {
    let owner = Peer::new();
    let (_, first) = publish(&owner, &IndexKeys::default(), &vec![1; 300_000]);
    let (second, _) = publish(&owner, &both(), &vec![2; 300_000]);
    let mut vault = Peer::new();
    vault.knows(&[&owner]);
    let a = follow(&vault, &first.id, true).unwrap();
    let b = follow(&vault, &owner.node.invite(&second, false).unwrap(), true).unwrap();
    vault.node.replicate(&a, Policy::default()).unwrap();
    let one = vault.node.replication_status().unwrap().used;
    vault.node.replication_limit(Some(one + 100_000)).unwrap();
    let status = vault.node.replicate(&b, Policy::default()).unwrap();
    assert_eq!(status.chunks_held, 0, "the private copy counts against the same limit");
    let report = vault.node.replication_status().unwrap();
    assert!(report.used <= one + 100_000, "{} {one}", report.used);
    vault.node.replication_limit(None).unwrap();
    assert_eq!(vault.node.replicate(&b, Policy::default()).unwrap().chunks_held, 1);
    vault.node.remove_replication(&b).unwrap();
    assert_eq!(vault.node.replication_status().unwrap().datasets.len(), 1);
}
