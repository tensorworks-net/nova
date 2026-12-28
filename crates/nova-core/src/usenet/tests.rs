use super::*;
use std::fs;

#[derive(Clone, Copy)]
struct Feed(&'static [u8]);
impl Bodies for Feed {
    fn body(&mut self, id: &str, _: &DownloadCancel) -> Result<Vec<u8>, String> {
        let start = match id {
            "one@test" => 0,
            "two@test" => 3,
            _ => return Err("unexpected article".into()),
        };
        let mut data =
            format!("=ybegin part=1 line=128 size=6 name=x\r\n=ypart begin={} end={}\r\n", start + 1, start + 3)
                .into_bytes();
        data.extend(self.0[start..start + 3].iter().map(|b| b.wrapping_add(42)));
        data.extend(b"\r\n=yend size=3 pcrc32=00000000\r\n");
        Ok(data)
    }
}
fn ids() -> Vec<String> {
    vec!["one@test".into(), "two@test".into()]
}

#[test]
fn nzb_selection_and_rejection() {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    write!(f,r#"<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file/><file><segments><segment number="2" bytes="27">two@test</segment><segment number="1">one@test</segment></segments></file></nzb>"#).unwrap();
    // Empty files must not change the selected posting.
    assert_eq!(wire::select(f.path(), 2).unwrap(), ids());
    for bad in [
        "<segment number=\"2\">a@b</segment>",
        "<segment number=\"1\">a@b&#13;&#10;QUIT</segment>",
        "<segment number=\"1\">a@b</segment><segment number=\"1\">b@c</segment>",
    ] {
        fs::write(f.path(), format!("<nzb><file>{bad}</file></nzb>")).unwrap();
        assert!(wire::select(f.path(), 1).is_err());
    }
    let body = Feed(b"abcdef").body("two@test", &DownloadCancel::new()).unwrap();
    assert!(wire::decode(&body, 0, 6).is_err());
    assert!(wire::decode(&body, 3, 7).is_err());
    assert!(wire::decode(&body[..body.len() - 30], 3, 6).is_err());
    assert_eq!(wire::decode(b"=ybegin line=128 size=1 name=x\r\n=}\r\n=yend size=1\r\n", 0, 1).unwrap(), [19]);
}

#[test]
fn only_verified_content_reaches_native_storage() {
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path()).unwrap();
    let root = hash_bytes(b"abcdef");
    let data = ids();
    assert!(node.ingest(&data, 6, Some(root), None, &mut Feed(b"abcdef")).is_err());
    node.set_extension(USENET, true).unwrap();
    assert!(node.ingest(&data, 6, None, None, &mut Feed(b"abcdef")).is_err());
    assert!(node.ingest(&data[..1], 6, Some(root), None, &mut Feed(b"abcdef")).is_err());
    assert!(node.ingest(&data, 6, Some(root), None, &mut Feed(b"abcdeg")).is_err());
    assert!(!node.files.has(&root));
    assert!(!node.files.has(&hash_bytes(b"abcdeg")));
    let link = node.ingest(&data, 6, Some(root), None, &mut Feed(b"abcdef")).unwrap();
    let map = link.load(&node, &mut node.fetcher()).unwrap();
    let path = node.files.path(&root);
    assert_eq!(fs::read(&path).unwrap(), b"abcdef");
    fs::remove_file(&path).unwrap();
    let restore = |expected: &Hash, map: &[u8], feed: Feed| {
        node.restore_articles(
            expected,
            6,
            map,
            None,
            node.files.object(expected).with_extension("usenet"),
            &DownloadCancel::new(),
            &mut |_| {},
            || Ok(feed),
        )
    };
    assert!(restore(&root, &map, Feed(b"abcdeg")).is_err());
    assert!(!node.files.has(&root));
    assert!(restore(&hash_bytes(b"badbad"), &map, Feed(b"abcdef")).is_err());
    assert!(!node.files.has(&hash_bytes(b"badbad")));
    assert!(restore(&root, &map[..map.len() - 1], Feed(b"abcdef")).is_err());
    // The first verified article survived the failed second article.
    assert_eq!(fs::read(restore(&root, &map, Feed(b"XXXdef")).unwrap()).unwrap(), b"abcdef");
}

#[test]
fn signed_mirror_preserves_torrent_and_serves_native_peers() {
    use sha1::{Digest, Sha1};
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path().join("publisher")).unwrap();
    node.generate_key("K", None).unwrap();
    let id = node.create_index("Dataset").unwrap().id;
    node.set_extension(crate::BITTORRENT, true).unwrap();
    node.set_extension(USENET, true).unwrap();
    let db = node.nzb_index(&id).unwrap();
    let mut bytes = b"d4:infod6:lengthi6e4:name1:x12:piece lengthi4e6:pieces40:".to_vec();
    bytes.extend(Sha1::digest(b"abcd"));
    bytes.extend(Sha1::digest(b"ef"));
    bytes.extend(b"ee");
    let path = tmp.path().join("x.torrent");
    fs::write(&path, bytes).unwrap();
    node.import_torrents(&id, &[path], &Default::default()).unwrap();
    let old = node.file(&id, 1).unwrap().file;
    let attach = |feed: Feed| node.attach_articles(&id, &db, 1, None, &ids(), || Ok(feed));
    assert!(attach(Feed(b"abcdeg")).unwrap_err().contains("piece 1"));
    assert_eq!(node.file(&id, 1).unwrap().file, old);
    assert!(!node.files.has(&hash_bytes(b"abcdeg")));
    attach(Feed(b"abcdef")).unwrap();
    let hit = node.file(&id, 1).unwrap();
    assert_eq!(hit.file.root, Some(hex::encode(hash_bytes(b"abcdef"))));
    let manifest = crate::entry::FileManifest::from_entry(&hit.file).unwrap();
    assert_eq!(crate::entry::FileManifest::decode(&manifest.encode()).unwrap(), manifest);
    assert!(manifest.source.unwrap().torrent().is_some());
    let v = node.publish(&id, "K", None).unwrap();
    let server = node.serve_direct().unwrap();
    let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
    reader.set_peers(vec![std::net::SocketAddr::from(([127, 0, 0, 1], server.port))]);
    reader.fetch(&v.id, Some(&v.signer), |_, _| {}).unwrap();
    let remote = reader.file(&v.index_id, 1).unwrap();
    let paths = reader.download(&remote, &[], Some(tmp.path()), |p| assert_eq!(p.via, "Nova")).unwrap();
    assert_eq!(fs::read(&paths[0]).unwrap(), b"abcdef");
}

#[test]
fn native_folder_selects_only_the_matching_mirror() {
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path().join("nova")).unwrap();
    let id = node.create_index("Data").unwrap().id;
    node.set_extension(USENET, true).unwrap();
    let dir = tmp.path().join("set");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("a"), "abcdef").unwrap();
    fs::write(dir.join("b"), "ghijkl").unwrap();
    node.add_files(&id, &[dir], &Default::default()).unwrap();
    node.attach_articles(&id, &node.nzb_index(&id).unwrap(), 1, Some("a"), &ids(), || Ok(Feed(b"abcdef"))).unwrap();
    let hit = node.file(&id, 1).unwrap();
    let members = node.folder_files(&hit).unwrap();
    assert!(hit.file.member(&members[0]).source.is_some());
    assert!(hit.file.member(&members[1]).source.is_none());

    // Later linking a torrent must keep the verified posting.
    use sha1::{Digest, Sha1};
    node.set_extension(crate::BITTORRENT, true).unwrap();
    let mut torrent =
        b"d4:infod5:filesld6:lengthi6e4:pathl1:aeed6:lengthi6e4:pathl1:beee4:name1:x12:piece lengthi12e6:pieces20:"
            .to_vec();
    torrent.extend(Sha1::digest(b"abcdefghijkl"));
    torrent.extend(b"ee");
    let path = tmp.path().join("set.torrent");
    fs::write(&path, torrent).unwrap();
    assert_eq!(node.import_torrents(&id, &[path], &Default::default()).unwrap().linked, 1);
    let linked = node.file(&id, 1).unwrap();
    let members = node.folder_files(&linked).unwrap();
    let file = linked.file.member(&members[0]);
    let source = Source::from_json(file.source.as_ref().unwrap()).unwrap();
    assert!(matches!(source, Source::Usenet(_)));
    assert_eq!(source.torrent().unwrap().file, Some(0));
}

#[test]
fn adding_a_mirror_after_publication_preserves_its_map() {
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path().join("publisher")).unwrap();
    node.generate_key("K", None).unwrap();
    let id = node.create_index("Data").unwrap().id;
    node.set_extension(USENET, true).unwrap();
    let path = tmp.path().join("a");
    fs::write(&path, "abcdef").unwrap();
    node.add_files(&id, &[path], &Default::default()).unwrap();
    let before = node.publish(&id, "K", None).unwrap();
    assert_eq!(crate::protocol::catalog(&node.files, &before.id).unwrap().0.content.count, 1);
    node.attach_articles(&id, &node.nzb_index(&id).unwrap(), 1, None, &ids(), || Ok(Feed(b"abcdef"))).unwrap();
    let after = node.publish(&id, "K", None).unwrap();
    assert_eq!(crate::protocol::catalog(&node.files, &after.id).unwrap().0.content.count, 2);
    let hit = node.file(&id, 1).unwrap();
    let root = hash_bytes(b"abcdef");
    let path = node.files.path(&root);
    fs::rename(&path, path.with_extension("usenet")).unwrap();
    // Recovery from a complete staged mirror requires no NNTP connection.
    let mut used = false;
    let paths = node.download(&hit, &[], Some(&tmp.path().join("out")), |p| used |= p.via == "Usenet").unwrap();
    assert!(used);
    assert_eq!(fs::read(&paths[0]).unwrap(), b"abcdef");
}

#[test]
fn cannot_attach_without_complete_verification_or_to_a_private_index() {
    use sha1::{Digest, Sha1};
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path().join("publisher")).unwrap();
    node.set_extension(crate::BITTORRENT, true).unwrap();
    node.set_extension(USENET, true).unwrap();
    for keys in [
        crate::IndexKeys { peering: Some(crate::Secret::generate()), encryption: None },
        crate::IndexKeys { peering: None, encryption: Some(crate::Secret::generate()) },
    ] {
        let id = node.create_private_index("private", &keys).unwrap().id;
        assert!(node.nzb_index(&id).is_err());
    }
    let id = node.create_index("Data").unwrap().id;
    let mut torrent =
        b"d4:infod5:filesld6:lengthi3e4:pathl1:aeed6:lengthi3e4:pathl1:beee4:name1:x12:piece lengthi6e6:pieces20:"
            .to_vec();
    torrent.extend(Sha1::digest(b"abcdef"));
    torrent.extend(b"ee");
    let path = tmp.path().join("cross.torrent");
    fs::write(&path, torrent).unwrap();
    node.import_torrents(&id, &[path], &Default::default()).unwrap();
    let result = node.attach_articles::<Feed>(&id, &node.nzb_index(&id).unwrap(), 1, Some("a"), &ids(), || {
        panic!("should reject before opening NNTP")
    });
    assert!(result.unwrap_err().contains("crosses file boundaries"));
    node.set_private_peers_only(true).unwrap();
    assert!(node.nzb_index(&id).is_err());
}
