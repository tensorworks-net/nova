//! Indexes that list other indexes.
use serde_json::json;
use std::{fs, path::Path, slice::from_ref};
use tempfile::tempdir;
use tensorworks_nova::{FetchOutcome, Hit, IndexKeys, Nova, Secret};

fn publisher(dir: &Path) -> Nova {
    let node = Nova::open(dir).unwrap();
    node.generate_key("main", None).unwrap();
    node
}

fn file(node: &Nova, index: &str, dir: &Path, name: &str) {
    let path = dir.join(name);
    fs::write(&path, name).unwrap();
    node.add_files(index, &[path], &Default::default()).unwrap();
}

fn entries(node: &Nova, index: &str) -> Vec<Hit> {
    node.search(Some(index), "", 100, 0).unwrap().hits
}

fn listed(node: &Nova, index: &str) -> Hit {
    entries(node, index).into_iter().find(|h| h.file.index().is_some()).unwrap()
}

#[test]
fn a_reader_follows_an_index_listed_in_another_one() {
    let tmp = tempdir().unwrap();
    let owner = publisher(&tmp.path().join("owner"));
    let films = owner.create_index("Films").unwrap().id;
    file(&owner, &films, tmp.path(), "film.txt");
    let hub = owner.create_index("Hub").unwrap().id;
    file(&owner, &hub, tmp.path(), "readme.txt");

    assert!(owner.addable_indexes(&hub).unwrap().is_empty(), "unpublished");
    assert!(owner.add_indexes(&hub, from_ref(&films), &Default::default()).is_err());
    let first = owner.publish(&films, "main", None).unwrap();
    assert_eq!(owner.addable_indexes(&hub).unwrap()[0].index_id, first.index_id);
    let fields = json!({"topic": "cinema"});
    owner.add_indexes(&hub, from_ref(&films), fields.as_object().unwrap()).unwrap();
    assert!(owner.addable_indexes(&hub).unwrap().is_empty());
    assert!(owner.add_indexes(&hub, from_ref(&films), &Default::default()).unwrap_err().contains("already"));
    assert!(owner.publish(&hub, "main", None).is_ok());
    assert!(owner.add_indexes(&hub, from_ref(&hub), &Default::default()).unwrap_err().contains("itself"));

    // Publishing moves the entry to the newest version and name.
    file(&owner, &films, tmp.path(), "sequel.txt");
    owner.rename_index(&films, "Movies").unwrap();
    let second = owner.publish(&films, "main", None).unwrap();
    let head = owner.publish(&hub, "main", None).unwrap();
    assert_eq!(head.count, 2);
    let index = listed(&owner, &hub).file.index().unwrap();
    assert_eq!((index.version, index.name.as_str()), (second.id.clone(), "Movies"));

    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    let signer = head.signer.clone();
    assert!(matches!(reader.fetch(&head.id, Some(&signer), |_, _| {}).unwrap(), FetchOutcome::Done { .. }));
    let hit = listed(&reader, &head.index_id);
    assert_eq!((hit.file.name.as_str(), hit.file.size, &hit.file.fields), ("Movies", 0, fields.as_object().unwrap()));
    assert_eq!(reader.search(None, "topic:cinema", 10, 0).unwrap().hits.len(), 1);
    assert!(reader.download(&hit, &[], Some(tmp.path()), |_| {}).unwrap_err().contains("Follow"));
    let FetchOutcome::Done { index } = reader.follow_listed(&hit, None, |_, _| {}).unwrap() else { panic!("trusted") };
    assert_eq!((index.index_id.as_str(), index.file_count), (first.index_id.as_str(), 2));
    assert_eq!(reader.followed().unwrap().len(), 2);

    // A follower can list it in turn. An entry that names a different index is refused.
    reader.generate_key("reader", None).unwrap();
    let own = reader.create_index("Own").unwrap().id;
    reader.add_indexes(&own, from_ref(&first.index_id), &Default::default()).unwrap();
    let mut forged = hit.clone();
    forged.file.source.as_mut().unwrap()["index_id"] = json!(head.index_id);
    let stranger = {
        let mut node = Nova::open(tmp.path().join("stranger")).unwrap();
        node.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
        node
    };
    assert!(stranger.follow_listed(&forged, Some(&signer), |_, _| {}).err().unwrap().contains("another"));
    // An unknown signer still needs approval.
    let asked = stranger.follow_listed(&hit, None, |_, _| {}).unwrap();
    assert!(matches!(asked, FetchOutcome::NeedsTrust { signer: s, .. } if s == signer));
    assert!(stranger.followed().unwrap().is_empty());
    assert!(stranger.follow_listed_index(&forged, |_, _| {}).err().unwrap().contains("another"));
    let followed = stranger.follow_listed_index(&hit, |_, _| {}).unwrap();
    assert_eq!(followed.index_id, first.index_id);
    assert!(matches!(stranger.fetch_light(&head.index_id, None).unwrap(), FetchOutcome::NeedsTrust { .. }));
    let light = stranger.follow_index(&head.index_id, true, |_, _| {}).unwrap();
    assert_eq!(light.index_id, head.index_id);
    assert!(matches!(stranger.fetch(&head.index_id, None, |_, _| {}).unwrap(), FetchOutcome::NeedsTrust { .. }));
}

#[test]
fn private_indexes_can_list_public_ones_but_are_never_listed() {
    let tmp = tempdir().unwrap();
    let node = publisher(&tmp.path().join("owner"));
    let open = node.create_index("Open").unwrap().id;
    node.publish(&open, "main", None).unwrap();
    let all = [(true, false), (false, true), (true, true)];
    let private: Vec<_> = all
        .map(|(peering, encryption)| IndexKeys {
            peering: peering.then(Secret::generate),
            encryption: encryption.then(Secret::generate),
        })
        .iter()
        .map(|keys| node.create_private_index("Secret", keys).unwrap().id)
        .collect();
    for id in &private {
        file(&node, id, tmp.path(), "note.txt");
        let version = node.publish(id, "main", None).unwrap();
        for name in [id, &version.id, &version.index_id] {
            assert!(node.add_indexes(&open, from_ref(name), &Default::default()).unwrap_err().contains("invite"));
        }
        assert_eq!(node.addable_indexes(id).unwrap().len(), 1);
        node.add_indexes(id, from_ref(&open), &Default::default()).unwrap();
        assert_eq!(node.publish(id, "main", None).unwrap().count, 2);
        assert_eq!(listed(&node, id).file.name, "Open");
    }
    assert!(node.addable_indexes(&open).unwrap().is_empty());
}

#[test]
fn incremental_publishes_match_a_fresh_one() {
    let tmp = tempdir().unwrap();
    let node = publisher(&tmp.path().join("owner"));
    let mut ids = vec![];
    for name in ["A", "B", "C"] {
        let id = node.create_index(name).unwrap().id;
        node.publish(&id, "main", None).unwrap();
        ids.push(id);
    }
    let hub = node.create_index("Hub").unwrap().id;
    file(&node, &hub, tmp.path(), "one.txt");
    node.publish(&hub, "main", None).unwrap();
    node.add_indexes(&hub, &ids, &Default::default()).unwrap();
    node.publish(&hub, "main", None).unwrap();
    let gone = entries(&node, &hub).into_iter().find(|h| h.file.name == "B").unwrap();
    node.remove_selected(&gone).unwrap();
    file(&node, &ids[0], tmp.path(), "new.txt");
    node.publish(&ids[0], "main", None).unwrap();
    let after = node.publish(&hub, "main", None).unwrap();
    // The directory depends on the entries alone, so changing the schema and back forces a rebuild.
    let config = node.index_config(&hub).unwrap();
    let deeper = tensorworks_nova::protocol::Config { depth: 2, ..Default::default() };
    node.configure(&hub, &deeper).unwrap();
    assert_ne!(node.publish(&hub, "main", None).unwrap().directory, after.directory);
    node.configure(&hub, &config).unwrap();
    assert_eq!(node.publish(&hub, "main", None).unwrap().directory, after.directory);
}

#[test]
fn entries_of_public_indexes_are_added_to_your_own_without_downloading_them() {
    let tmp = tempdir().unwrap();
    let owner = publisher(&tmp.path().join("owner"));
    let films = owner.create_index("Films").unwrap().id;
    file(&owner, &films, tmp.path(), "film.txt");
    let album = tmp.path().join("Album");
    for path in ["Disc 1/a.txt", "Disc 1/b.txt", "cover.txt"] {
        fs::create_dir_all(album.join(path).parent().unwrap()).unwrap();
        fs::write(album.join(path), path).unwrap();
    }
    owner.add_files(&films, &[album], json!({"rating": 9}).as_object().unwrap()).unwrap();
    let other = owner.create_index("Other").unwrap().id;
    let other = owner.publish(&other, "main", None).unwrap();
    owner.add_indexes(&films, from_ref(&other.index_id), &Default::default()).unwrap();
    let head = owner.publish(&films, "main", None).unwrap();
    let server = owner.serve_direct().unwrap();

    let mut reader = publisher(&tmp.path().join("reader"));
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    assert!(matches!(reader.fetch(&head.id, Some(&head.signer), |_, _| {}).unwrap(), FetchOutcome::Done { .. }));
    let hit = |name: &str| entries(&reader, &head.index_id).into_iter().find(|h| h.file.name == name).unwrap();
    let mine = reader.create_index("Mine").unwrap().id;
    assert!(!reader.add_entry(&mine, &hit("film.txt"), None).unwrap(), "not downloaded yet");
    assert!(!reader.add_entry(&mine, &hit("Album"), None).unwrap());
    assert!(!reader.add_entry(&mine, &hit("Album"), Some("Disc 1")).unwrap());
    assert!(!reader.add_entry(&mine, &hit("Album"), Some("Disc 1/b.txt")).unwrap());
    assert!(reader.add_entry(&mine, &hit("Album"), Some("Disc 2")).is_err());
    assert!(reader.add_entry(&mine, &hit("Other"), None).unwrap());
    for name in ["film.txt", "Album", "Other"] {
        assert!(reader.add_entry(&mine, &hit(name), None).unwrap_err().contains("already"));
    }
    let own = entries(&reader, &mine);
    let own = |name: &str| own.iter().find(|h| h.file.name == name).unwrap();
    assert_eq!(own("Album").file.fields["rating"], 9);
    assert_eq!(own("film.txt").file.root, hit("film.txt").file.root);
    let paths = |name: &str| reader.folder_files(own(name)).unwrap().into_iter().map(|f| f.path).collect::<Vec<_>>();
    assert_eq!(paths("Album"), ["Disc 1/a.txt", "Disc 1/b.txt", "cover.txt"]);
    assert_eq!(paths("Disc 1"), ["a.txt", "b.txt"]);
    assert_eq!(own("Other").file.index().unwrap().index_id, other.index_id);
    assert_eq!(own("b.txt").file.size, 12);
    assert_eq!(reader.search(Some(&mine), "cover", 10, 0).unwrap().hits.len(), 1, "names in folders are found");
    let version = reader.publish(&mine, "main", None).unwrap();
    assert_eq!(version.count, 5);

    // Someone who follows the new index gets the files from whoever has them.
    let (mut third, here) = (Nova::open(tmp.path().join("third")).unwrap(), reader.serve_direct().unwrap());
    third.set_peers(vec![([127, 0, 0, 1], here.port).into(), ([127, 0, 0, 1], server.port).into()]);
    assert!(third.fetch(&version.id, Some(&version.signer), |_, _| {}).is_ok());
    let disc = entries(&third, &version.index_id).into_iter().find(|h| h.file.name == "Disc 1").unwrap();
    third.download(&disc, &[], Some(&tmp.path().join("out")), |_| {}).unwrap();
    assert_eq!(fs::read_to_string(tmp.path().join("out/Disc 1/b.txt")).unwrap(), "Disc 1/b.txt");

    // Once the file is here, readers can get it from this device.
    reader.download(&hit("film.txt"), &[], Some(tmp.path()), |_| {}).unwrap();
    let second = reader.create_index("Second").unwrap().id;
    assert!(reader.add_entry(&second, &hit("film.txt"), None).unwrap());
}

#[test]
fn entries_of_private_indexes_stay_there_and_files_go_to_public_ones() {
    let tmp = tempdir().unwrap();
    let node = publisher(&tmp.path().join("owner"));
    let open = node.create_index("Open").unwrap().id;
    let target = node.create_index("Target").unwrap().id;
    file(&node, &open, tmp.path(), "open.txt");
    let listed = node.publish(&open, "main", None).unwrap();
    for (peering, encryption) in [(true, false), (false, true), (true, true)] {
        let keys = IndexKeys { peering: peering.then(Secret::generate), encryption: encryption.then(Secret::generate) };
        let id = node.create_private_index("Secret", &keys).unwrap().id;
        file(&node, &id, tmp.path(), "secret.txt");
        let refused = node.add_entry(&target, &entries(&node, &id)[0], None).unwrap_err();
        assert!(refused.contains("cannot be added"), "{refused}");
        assert!(node.add_entry(&id, &entries(&node, &open)[0], None).unwrap_err().contains("own copies"));
        // An index can be listed anywhere.
        let hub = node.create_index("Hub").unwrap().id;
        node.add_indexes(&hub, from_ref(&open), &Default::default()).unwrap();
        assert!(node.add_entry(&id, &entries(&node, &hub)[0], None).unwrap());
        assert!(node.add_entry(&open, &entries(&node, &hub)[0], None).unwrap_err().contains("itself"));
        assert_eq!(entries(&node, &id).iter().filter_map(|h| h.file.index()).next().unwrap().version, listed.id);
        assert_eq!(node.publish(&id, "main", None).unwrap().count, 2);
    }
    assert!(entries(&node, &target).is_empty());
}
