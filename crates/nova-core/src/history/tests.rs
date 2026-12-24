use super::*;
use serde_json::{json, Map, Value};

fn fields(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn add(node: &Nova, id: &str, dir: &Path, name: &str, text: &str) -> u64 {
    std::fs::write(dir.join(name), text).unwrap();
    node.add_files(id, &[dir.join(name)], &Map::new()).unwrap();
    node.search(Some(id), "", 1000, 0).unwrap().hits.iter().map(|h| h.file.id).max().unwrap()
}

fn listed(changes: &Changes) -> Vec<(ChangeKind, String)> {
    let name = |c: &Change| c.after.as_ref().or(c.before.as_ref()).unwrap().name.clone();
    changes.entries.iter().map(|c| (c.kind, name(c))).collect()
}

#[test]
fn unpublished_edits_become_the_changes_of_the_next_version() {
    use ChangeKind::*;
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path().join("node")).unwrap();
    node.generate_key("main", None).unwrap();
    let id = node.create_index("Songs").unwrap().id;
    let ids: Vec<_> = ["a", "b", "c", "d"].iter().map(|n| add(&node, &id, dir.path(), n, n)).collect();
    // Nothing is published yet, so all of it is new.
    assert!(node.versions(&id).unwrap().is_empty());
    assert_eq!(node.unpublished_changes(&id, 0, 9).unwrap().added, 4);
    assert_eq!(node.unpublished_among(&id, &ids).unwrap().len(), 4);
    let first = node.publish(&id, "main", None).unwrap();
    assert!(node.unpublished_changes(&id, 0, 9).unwrap().is_empty());
    assert!(node.unpublished_among(&id, &ids).unwrap().is_empty());

    node.set_fields(&id, ids[0], fields(json!({"genre": "Dub"}))).unwrap();
    // An edit that was undone is not a change, and neither is a file that came and went.
    node.set_fields(&id, ids[1], fields(json!({"genre": "Rock"}))).unwrap();
    node.set_fields(&id, ids[1], Map::new()).unwrap();
    let gone = add(&node, &id, dir.path(), "x", "x");
    node.remove_file(&id, gone).unwrap();
    node.remove_file(&id, ids[2]).unwrap();
    let new = add(&node, &id, dir.path(), "e", "e");
    node.rename_index(&id, "Tunes").unwrap();
    let draft = node.unpublished_changes(&id, 0, 9).unwrap();
    assert_eq!(listed(&draft), [(Added, "e".into()), (Changed, "a".into()), (Removed, "c".into())]);
    assert_eq!(draft.renamed, Some(("Songs".into(), "Tunes".into())));
    assert_eq!(draft.entries[1].before.as_ref().unwrap().fields, Map::new());
    assert_eq!(
        node.unpublished_among(&id, &[ids[0], ids[1], ids[3], new]).unwrap(),
        HashMap::from([(ids[0], Changed), (new, Added)])
    );

    let second = node.publish(&id, "main", None).unwrap();
    let versions = node.versions(&id).unwrap();
    assert_eq!(versions.iter().map(|v| (v.seq, v.count)).collect::<Vec<_>>(), [(1, 4), (0, 4)]);
    assert!(versions.iter().all(|v| v.stored_at.is_some()));
    // The history shows what the draft did, also in pages.
    assert_eq!(node.version_changes(&id, &second.id, 0, 9).unwrap(), draft);
    let page = node.version_changes(&id, &second.id, 1, 1).unwrap();
    assert_eq!((page.total(), listed(&page)), (3, vec![(Changed, "a".into())]));
    let start = node.version_changes(&id, &first.id, 0, 2).unwrap();
    assert_eq!((start.added, start.total(), start.entries.len()), (4, 4, 2));
    assert!(start.renamed.is_none());
}

#[test]
fn a_reader_sees_versions_from_before_it_followed() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path().join("node")).unwrap();
    let key = node.generate_key("main", None).unwrap();
    let id = node.create_index("Songs").unwrap().id;
    // Enough for the tree to grow new levels between versions.
    let many = |n: std::ops::Range<usize>| -> Vec<PathBuf> {
        let write = |i| {
            let path = dir.path().join(format!("f{i}"));
            std::fs::write(&path, "same").unwrap();
            path
        };
        n.map(write).collect()
    };
    node.add_files(&id, &many(0..3), &Map::new()).unwrap();
    node.publish(&id, "main", None).unwrap();
    node.add_files(&id, &many(3..2400), &Map::new()).unwrap();
    node.publish(&id, "main", None).unwrap();
    for file in 1..=2395 {
        node.remove_file(&id, file).unwrap();
    }
    let last = node.publish(&id, "main", None).unwrap();
    let server = node.serve_direct().unwrap();
    for light in [false, true] {
        let mut reader = Nova::open(dir.path().join(format!("reader-{light}"))).unwrap();
        reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
        let trust = Some(key.public_key.as_str());
        if light {
            reader.fetch_light(&last.id, trust).unwrap();
        } else {
            reader.fetch(&last.id, trust, |_, _| ()).unwrap();
        }
        let versions = reader.versions(&last.index_id).unwrap();
        let counts = |v: &Version| {
            let c = reader.version_changes(&last.index_id, &v.id, 0, 1).unwrap();
            assert_eq!(c.entries.len(), 1);
            assert!(c.entries[0].after.is_some() || c.entries[0].before.is_some());
            [c.added, c.changed, c.removed]
        };
        assert_eq!(versions.iter().map(counts).collect::<Vec<_>>(), [[0, 0, 2395], [2397, 0, 0], [3, 0, 0]]);
    }
    // Without peers the versions are still listed, and changes that are missing here say why.
    let mut reader = Nova::open(dir.path().join("offline")).unwrap();
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    reader.fetch_light(&last.id, Some(key.public_key.as_str())).unwrap();
    reader.set_peers(vec![]);
    drop(server);
    let versions = reader.versions(&last.index_id).unwrap();
    assert_eq!(versions.len(), 3);
    let exact = crate::version_url(&versions[1].id, 1);
    let missing = reader.resolve_url(&exact).unwrap_err();
    assert!(missing.contains("unavailable"), "{missing}");
    let error = reader.version_changes(&last.index_id, &versions[1].id, 0, 9).unwrap_err();
    assert!(error.starts_with("Peers that are online do not have"), "{error}");
}

#[test]
fn a_publication_that_failed_late_leaves_its_changes_unpublished() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path().join("node")).unwrap();
    for key in ["main", "other"] {
        node.generate_key(key, None).unwrap();
    }
    let id = node.create_index("Songs").unwrap().id;
    let a = add(&node, &id, dir.path(), "a", "a");
    node.publish(&id, "main", None).unwrap();
    let b = add(&node, &id, dir.path(), "b", "b");
    assert!(node.publish(&id, "other", None).is_err());
    assert_eq!(node.unpublished_among(&id, &[a, b]).unwrap(), HashMap::from([(b, ChangeKind::Added)]));
    assert_eq!(node.unpublished_changes(&id, 0, 9).unwrap().added, 1);
}

#[test]
fn encrypted_indexes_have_a_history_for_readers() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path().join("node")).unwrap();
    node.generate_key("main", None).unwrap();
    let keys = crate::IndexKeys { encryption: Some(crate::Secret::generate()), ..Default::default() };
    let id = node.create_private_index("Vault", &keys).unwrap().id;
    let a = add(&node, &id, dir.path(), "a", "a");
    node.publish(&id, "main", None).unwrap();
    assert!(node.unpublished_among(&id, &[a]).unwrap().is_empty());
    node.set_fields(&id, a, fields(json!({"genre": "Dub"}))).unwrap();
    assert_eq!(node.unpublished_among(&id, &[a]).unwrap().len(), 1);
    let v = node.publish(&id, "main", None).unwrap();
    assert_eq!(node.version_changes(&id, &v.id, 0, 9).unwrap().changed, 1);
}

#[test]
fn permanent_links_resolve_the_last_record_and_exact_links_never_drift() -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path().join("publisher"))?;
    let signer = node.generate_key("main", None)?;
    let id = node.create_index("Songs")?.id;
    let entry = add(&node, &id, dir.path(), "song", "same bytes");
    let first = node.publish(&id, "main", None)?;
    let stable = crate::url(&first.index_id, Some(entry));
    let exact = crate::version_url(&first.id, entry);
    let second_fields = fields(json!({"genre":"Dub"}));
    node.set_fields(&id, entry, second_fields.clone())?;
    let second = node.publish(&id, "main", None)?;
    assert_eq!(node.resolve_url(&stable)?.unwrap().file.fields, second_fields);
    assert!(node.resolve_url(&exact)?.unwrap().file.fields.is_empty());

    node.remove_file(&id, entry)?;
    assert_eq!(node.resolve_url(&stable)?.unwrap().removed_in, None, "a draft cannot remove a signed record");
    let removed = node.publish(&id, "main", None)?;
    let replaced = add(&node, &id, dir.path(), "song", "same bytes");
    assert_ne!(entry, replaced);
    let last = node.publish(&id, "main", None)?;
    let check = |reader: &Nova| -> Result<(), String> {
        let record = reader.resolve_url(&stable)?.unwrap();
        assert_eq!(record.version, second.id);
        assert_eq!(record.index_id, first.index_id);
        assert_eq!(record.file.fields, second_fields);
        assert_eq!(record.removed_in, Some(removed.seq));
        assert_eq!(record.version_url(), crate::version_url(&second.id, entry));
        let pinned = reader.resolve_url(&exact)?.unwrap();
        assert_eq!((pinned.seq, pinned.removed_in), (0, None));
        assert!(pinned.file.fields.is_empty());
        assert!(reader.resolve_url(&crate::version_url(&last.id, entry))?.is_none());
        assert!(reader.resolve_url(&crate::version_url(&first.id, replaced))?.is_none());
        assert!(reader.resolve_url(&crate::url(&first.index_id, Some(99)))?.is_none());
        Ok(())
    };
    check(&node)?;
    let other = node.create_index("Other")?.id;
    add(&node, &other, dir.path(), "other", "other bytes");
    let other = node.publish(&other, "main", None)?;
    assert!(node.resolve_entry(&id, entry, Some(&other.id)).is_err());
    let server = node.serve_direct().unwrap();
    let mut reader = Nova::open(dir.path().join("reader"))?;
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    reader.fetch_light(&last.id, Some(&signer.public_key))?;
    check(&reader)?;
    assert_eq!(reader.followed()?[0].version, last.id);
    reader.set_peers(vec![]);
    check(&reader)?;
    Ok(())
}
