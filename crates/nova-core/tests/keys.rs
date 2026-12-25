//! The master key is shared by a process, so one test covers its whole life.
use std::{collections::HashMap, fs, path::Path};
use tensorworks_nova::{FetchOutcome, IndexKeys, KeyBackup, KeyKind, KeyLock, Nova, Protection, Secret, StoredKey};

fn files(dir: &Path) -> HashMap<String, Vec<u8>> {
    let mut found = HashMap::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, name) = (e.path(), e.file_name().into_string().unwrap());
        if path.is_dir() {
            found.extend(files(&path));
        } else if name.ends_with(".key") || path.parent().unwrap().ends_with("keys") {
            found.insert(name, fs::read(path).unwrap());
        }
    }
    found
}

fn hides(files: &HashMap<String, Vec<u8>>, secret: &[u8; 32]) -> bool {
    let text = hex::encode(secret);
    files.values().all(|b| !b.windows(32).any(|w| w == secret) && !b.windows(64).any(|w| w == text.as_bytes()))
}

fn ids(keys: &[StoredKey]) -> Vec<String> {
    keys.iter().map(|k| k.id.clone()).collect()
}

fn raw(text: &str) -> [u8; 32] {
    hex::decode(text.rsplit('-').next().unwrap()).unwrap().try_into().unwrap()
}

#[test]
fn keys_are_sealed_moved_and_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| dir.path().join(n));
    let node = Nova::open(&a).unwrap();
    let keys = IndexKeys { peering: Some(Secret::generate()), encryption: Some(Secret::generate()) };
    let index = node.create_private_index("Deals", &keys).unwrap().id;
    let main = node.generate_key("main", None).unwrap();
    node.generate_key("careful", Some("horse")).unwrap();
    let published = node.publish(&index, "main", None).unwrap();
    let peer = node.peer_identity().unwrap().peer_id;
    let signing: serde_json::Value = serde_json::from_slice(&files(&a)["main.json"]).unwrap();
    let secrets = [
        raw(&keys.peering_text().unwrap()),
        raw(&keys.encryption_text().unwrap()),
        raw(signing["secret_key"].as_str().unwrap()),
        files(&a)["peer.key"].clone().try_into().unwrap(),
    ];
    assert!(secrets.iter().all(|s| !hides(&files(&a), s)));
    assert_eq!(main.protection, Protection::None);

    // Turning the keystore on encrypts what earlier versions wrote, and everything still works.
    tensorworks_nova::activate_for_tests();
    node.upgrade_keys().unwrap();
    assert!(secrets.iter().all(|s| hides(&files(&a), s)));
    let node = Nova::open(&a).unwrap();
    assert_eq!(node.peer_identity().unwrap().peer_id, peer);
    assert_eq!(node.index_keys(&index).unwrap(), keys);
    assert!(node.publish(&index, "main", None).unwrap_err().starts_with("Nothing has changed"));
    node.rename_index(&index, "More deals").unwrap();
    assert_eq!(node.publish(&index, "main", None).unwrap().signer, published.signer);
    node.rename_index(&index, "Deals").unwrap();
    let all = node.all_keys().unwrap();
    let shape: Vec<_> = all.iter().map(|k| (k.kind, k.title(), k.protection, k.readable)).collect();
    assert_eq!(
        shape,
        [
            (KeyKind::Signing, "careful".into(), Protection::Passphrase, true),
            (KeyKind::Signing, "main".into(), Protection::Keystore, true),
            (KeyKind::Peering, "Deals".into(), Protection::Keystore, true),
            (KeyKind::Encryption, "Deals".into(), Protection::Keystore, true),
        ]
    );
    assert_eq!(all[1].indexes, ["Deals"]);
    assert_eq!(raw(&node.key_text(&all[2].id).unwrap()), secrets[0]);
    assert_eq!(raw(&node.key_text(&all[3].id).unwrap()), secrets[1]);

    // An encrypted file shows nothing, not even names, and never holds the peer identity.
    let file = dir.path().join("keys.json");
    assert!(node.export_keys(&file, &[], None, false).is_err());
    assert!(node.export_keys(&file, &["signing:00".into()], None, false).is_err());
    assert_eq!(node.export_keys(&file, &ids(&all), Some("battery"), false).unwrap(), 4);
    assert!(node.export_keys(&file, &ids(&all), Some("battery"), false).is_err(), "it must not overwrite");
    let text = fs::read_to_string(&file).unwrap();
    assert!(!text.contains("Deals") && !text.contains("main") && !text.contains(&main.public_key));
    let plain = dir.path().join("plain.json");
    node.export_keys(&plain, &ids(&all)[1..2], None, false).unwrap();
    let text = fs::read_to_string(&plain).unwrap();
    assert!(text.contains(&hex::encode(secrets[2])));
    assert!(!secrets.iter().enumerate().any(|(i, s)| i != 2 && text.contains(&hex::encode(s))));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&plain).unwrap().permissions().mode() & 0o077, 0);
    }

    // Another device takes them all. A different key keeps its name.
    let other = Nova::open(&b).unwrap();
    let taken = other.generate_key("main", None).unwrap();
    let own = other.peer_identity().unwrap().peer_id;
    let backup = KeyBackup::read(&file).unwrap();
    assert!(backup.encrypted());
    assert!(other.import_keys(&backup, None, None).is_err());
    assert!(other.import_keys(&backup, Some("wrong"), None).is_err());
    assert_eq!(other.all_keys().unwrap().len(), 1);
    let result = other.import_keys(&backup, Some("battery"), None).unwrap();
    assert_eq!((result.added, result.present), (4, 0));
    let result = other.import_keys(&backup, Some("battery"), None).unwrap();
    assert_eq!((result.added, result.present), (0, 4));
    let moved = other.all_keys().unwrap();
    assert_eq!(moved.len(), 5);
    assert!(all.iter().all(|k| moved.iter().any(|m| m.id == k.id && m.protection == k.protection)));
    assert!(moved.iter().filter(|k| k.kind != KeyKind::Signing).all(|k| k.title() == "Deals"));
    let named = |name: &str| other.keys().unwrap().into_iter().find(|k| k.name == name).unwrap().public_key;
    assert_eq!((named("main"), named("main-2")), (taken.public_key, main.public_key.clone()));
    assert_ne!(other.peer_identity().unwrap().peer_id, peer);
    assert_eq!(other.peer_identity().unwrap().peer_id, own);
    assert!(secrets.iter().all(|s| hides(&files(&b), s)));
    let local = other.create_index("Local").unwrap().id;
    assert!(other.publish(&local, "careful", Some("battery")).is_err());
    other.publish(&local, "careful", Some("horse")).unwrap();
    let freed = other.protect_key("careful", Some("horse"), KeyLock::Keystore).unwrap();
    assert_eq!(freed.protection, Protection::Keystore);
    other.rename_index(&local, "Here").unwrap();
    other.publish(&local, "careful", None).unwrap();

    // The imported encryption key opens the index when the invite leaves it out.
    let server = node.serve_direct().unwrap();
    let mut other = other;
    other.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
    let invite = node.invite(&index, false).unwrap();
    assert!(matches!(other.fetch(&invite, None, |_, _| {}).unwrap(), FetchOutcome::Done { .. }));
    let followed = other.followed().unwrap().remove(0);
    assert!(other.index_access(&followed.index_id).unwrap().readable);

    // Without its master key a profile says so, takes a new identity and recovers from the backup.
    tensorworks_nova::activate_for_tests();
    let node = Nova::open(&a).unwrap();
    assert_eq!(node.unreadable_keys(), 3);
    assert!(node.indexes().unwrap().is_empty());
    let lost = node.all_keys().unwrap();
    assert_eq!(ids(&lost), ids(&all));
    assert_eq!(lost.iter().map(|k| k.readable).collect::<Vec<_>>(), [true, false, false, false]);
    assert!(node.publish(&index, "main", None).is_err());
    assert!(node.export_keys(&dir.path().join("lost.json"), &ids(&lost), None, false).is_err());
    assert_ne!(node.peer_identity().unwrap().peer_id, peer);
    let result = node.import_keys(&backup, Some("battery"), None).unwrap();
    assert_eq!((result.added, result.present), (3, 1));
    assert_eq!(node.unreadable_keys(), 0);
    assert_eq!(node.publish(&index, "main", None).unwrap().signer, main.public_key);
    assert_eq!(node.index_keys(&index).unwrap(), keys);

    // Damaged or foreign files change nothing.
    let node = Nova::open(&c).unwrap();
    for bad in ["{}", "[]", r#"{"format":"nova-keys","version":2,"keys":[]}"#, r#"{"format":"nova-keys","version":1}"#]
    {
        fs::write(&plain, bad).unwrap();
        assert!(KeyBackup::read(&plain).is_err(), "{bad}");
    }
    let good = format!(r#"{{"kind":"peering","secret":"{}"}}"#, hex::encode(secrets[0]));
    for bad in [r#"{"kind":"peering","secret":"00"}"#, r#"{"kind":"signing","name":"../x","secret":"00"}"#] {
        fs::write(&plain, format!(r#"{{"format":"nova-keys","version":1,"keys":[{good},{bad}]}}"#)).unwrap();
        assert!(node.import_keys(&KeyBackup::read(&plain).unwrap(), None, None).is_err(), "{bad}");
    }
    assert!(node.all_keys().unwrap().is_empty());
}
