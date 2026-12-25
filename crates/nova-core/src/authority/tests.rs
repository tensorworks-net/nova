use super::*;
use crate::{files::hash_bytes, FetchOutcome};

fn role(keys: &[&str], required: usize) -> Quorum {
    Quorum { keys: keys.iter().map(|k| k.to_string()).collect(), required }
}

#[test]
fn separate_roles_upgrade_rotate_and_preserve_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let n = Nova::open(dir.path()).unwrap();
    let [owner, mint, revoke, a, b] =
        ["owner", "issuer", "remover", "A", "B"].map(|k| n.generate_key(k, None).unwrap().public_key);
    let id = n.create_index("Shared").unwrap().id;
    let legacy = n.publish(&id, "owner", None).unwrap();
    let mut policy = PublishingPolicy {
        root: role(&[&owner], 1),
        mint: role(&[&mint], 1),
        revoke: role(&[&revoke], 1),
        publish: role(&[&a], 1),
    };
    let change = |key: &str, head: &str, p: &PublishingPolicy| {
        n.publish_signed(&id, &[(key, None)], Some((Some(head), p.clone())))
    };
    assert!(change("issuer", &legacy.id, &policy).is_err());
    let v1 = change("owner", &legacy.id, &policy).unwrap();
    assert_eq!(v1.index_id, legacy.id);
    let path = dir.path().join("draft.txt");
    std::fs::write(&path, "draft").unwrap();
    n.add_files(&id, &[path], &Default::default()).unwrap();
    for key in ["issuer", "owner", "remover", "B"] {
        assert!(n.publish(&id, key, None).is_err());
        assert!(n.is_publishable(&id).unwrap());
    }
    policy.publish.keys.push(b.clone());
    assert!(change("issuer", &legacy.id, &policy).is_err());
    assert!(change("remover", &v1.id, &policy).is_err());
    let v2 = change("issuer", &v1.id, &policy).unwrap();
    assert_eq!(v2.directory, legacy.directory);
    let diff = n.version_changes(&id, &v2.id, 0, 10).unwrap();
    assert!(!diff.is_empty());
    assert_eq!(diff.total(), 0);
    assert_eq!(diff.publishing.unwrap().1.publish.keys.len(), 2);
    assert!(n.is_publishable(&id).unwrap());
    let v3 = n.publish(&id, "A", None).unwrap();
    assert_eq!(v3.count, 1);
    policy.publish.keys.remove(0);
    assert!(change("issuer", &v3.id, &policy).is_err());
    let v4 = change("remover", &v3.id, &policy).unwrap();
    n.rename_index(&id, "Renamed").unwrap();
    assert!(n.publish(&id, "A", None).is_err());
    let v5 = n.publish(&id, "B", None).unwrap();
    assert_eq!(v5.prev, Some(v4.id));
    policy.root = role(&[&b], 1);
    assert!(change("issuer", &v5.id, &policy).is_err());
    let v6 = change("owner", &v5.id, &policy).unwrap();
    policy.revoke = role(&[], 1);
    assert!(change("owner", &v6.id, &policy).is_err());
    let v7 = change("B", &v6.id, &policy).unwrap();
    assert_eq!(n.versions(&id).unwrap().len(), 8);
    assert_eq!(n.fetched_index(&v7.id).unwrap().index_id, legacy.id);
    assert_eq!(n.fetched_index(&v3.id).unwrap().file_count, 1);
}

#[test]
fn distinct_thresholds_and_invalid_policies() {
    let dir = tempfile::tempdir().unwrap();
    let n = Nova::open(dir.path()).unwrap();
    let [a, b, c] = ["A", "B", "C"].map(|k| n.generate_key(k, None).unwrap().public_key);
    let id = n.create_index("Committee").unwrap().id;
    let mut p = PublishingPolicy {
        publish: role(&[&a, &b], 2),
        mint: role(&[], 1),
        revoke: role(&[], 1),
        root: role(&[&b, &c], 2),
    };
    let ab = [("A", None), ("B", None)];
    let bc = [("B", None), ("C", None)];
    let abc = [("A", None), ("B", None), ("C", None)];
    for creds in [&ab[..], &bc[..], &[("A", None), ("B", None), ("C", None), ("A", None)]] {
        assert!(n.publish_signed(&id, creds, Some((None, p.clone()))).is_err());
    }
    for invalid in [
        role(&[&a], 0),
        role(&[&a], 2),
        role(&[&a, &a], 2),
        role(&[], 1),
        role(&["bad"], 1),
        role(&[&"00".repeat(32)], 1),
    ] {
        let mut bad = p.clone();
        bad.root = invalid;
        assert!(n.publish_signed(&id, &abc, Some((None, bad))).is_err())
    }
    let first = n.publish_signed(&id, &abc, Some((None, p.clone()))).unwrap();
    assert_eq!(first.index_id.len(), 64);
    assert_eq!(first.index_id, first.id);
    n.rename_index(&id, "Changed").unwrap();
    assert!(n.publish(&id, "A", None).is_err());
    assert!(n.publish_signed(&id, &bc, None).is_err());
    let second = n.publish_signed(&id, &ab, None).unwrap();
    p.publish.required = 1;
    assert!(n.publish_signed(&id, &ab, Some((Some(&second.id), p.clone()))).is_err());
    let third = n.publish_signed(&id, &bc, Some((Some(&second.id), p))).unwrap();
    assert_eq!(third.index_id, first.id);
    assert_eq!(n.fetched_index(&third.id).unwrap().name, "Changed");
}

#[test]
fn reject_forged_chain_even_with_valid_individual_signatures() {
    let owner = SigningKey::from_bytes(&[7; 32]);
    let other = SigningKey::from_bytes(&[8; 32]);
    let policy = PublishingPolicy::single(hex::encode(owner.verifying_key().as_bytes()));
    let genesis = Manifest::genesis("Index", &[1; 32], 1, &owner)
        .approve(policy.clone(), 2, std::slice::from_ref(&owner), None)
        .unwrap();
    let h = hash_bytes(&genesis.encode());
    let next = Manifest::genesis("Next", &[2; 32], 2, &owner)
        .approve(policy, 3, std::slice::from_ref(&owner), Some((&genesis, &h)))
        .unwrap();
    let check = |m: &Manifest| index::verify_chain(m, &hash_bytes(&m.encode()), &mut |_| Ok(genesis.encode()));
    assert!(check(&next).is_ok());
    let mut tampered = next.clone();
    tampered.authority.as_mut().unwrap().policy.publish.required = 0;
    assert!(tampered.verify().is_err());
    let mut altered = next.clone();
    altered.name.push('!');
    assert!(altered.verify().is_err());
    let mut forged = next.clone();
    forged.authority.as_mut().unwrap().signers = vec![hex::encode(other.verifying_key().as_bytes())];
    for escalate in [false, true] {
        if escalate {
            forged.authority.as_mut().unwrap().policy =
                PublishingPolicy::single(hex::encode(other.verifying_key().as_bytes()));
        }
        let proof = other.sign(&forged.approval_message());
        forged.authority.as_mut().unwrap().signatures = vec![ByteBuf::from(proof.to_bytes().to_vec())];
        forged.verify().unwrap();
        assert!(check(&forged).is_err());
    }
    let mut fake = genesis.clone();
    fake.authority = None;
    let downgrade = Manifest::next(&fake, &h, "Next", &[2; 32], 2, &owner).unwrap();
    downgrade.verify().unwrap();
    assert!(check(&downgrade).is_err());
}

#[test]
fn independent_devices_follow_publish_refresh_and_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Nova::open(dir.path().join("alice")).unwrap();
    let mut b = Nova::open(dir.path().join("bob")).unwrap();
    let mut reader = Nova::open(dir.path().join("reader")).unwrap();
    let owner = a.generate_key("owner", None).unwrap();
    let writer = b.generate_key("writer", None).unwrap();
    let id = a.create_index("Shared").unwrap().id;
    let path = dir.path().join("first.txt");
    std::fs::write(&path, "one").unwrap();
    a.add_files(&id, std::slice::from_ref(&path), &Default::default()).unwrap();
    let mut policy = PublishingPolicy::single(owner.public_key.clone());
    policy.publish.keys.push(writer.public_key.clone());
    let first = a.publish_signed(&id, &[("owner", None)], Some((None, policy.clone()))).unwrap();
    let server = a.serve_direct().unwrap();
    let addr = (std::net::Ipv4Addr::LOCALHOST, server.port).into();
    for peer in [&mut b, &mut reader] {
        peer.set_peers(vec![addr]);
        assert!(matches!(peer.fetch(&first.id, Some(&first.signer), |_, _| {}).unwrap(), FetchOutcome::Done { .. }));
    }
    assert!(reader.update_working_copy(&first.id).is_err());
    let copy = b.update_working_copy(&first.id).unwrap();
    assert_eq!(copy.file_count, 1);
    assert!(!b.is_publishable(&copy.id).unwrap());
    b.add_files(&copy.id, &[path], &Default::default()).unwrap();
    let second = b.publish(&copy.id, "writer", None).unwrap();
    assert_eq!(second.count, 2);
    let bs = b.serve_direct().unwrap();
    let other = (std::net::Ipv4Addr::LOCALHOST, bs.port).into();
    a.set_peers(vec![other]);
    reader.set_peers(vec![other]);
    let FetchOutcome::Done { index } = reader.fetch(&first.id, None, |_, _| {}).unwrap() else {
        panic!("trust changed")
    };
    assert_eq!(index.id, second.id);
    assert_eq!(a.update_working_copy(&id).unwrap().file_count, 2);
    policy.publish.keys.pop();
    let third = a.publish_signed(&id, &[("owner", None)], Some((Some(&second.id), policy))).unwrap();
    b.rename_index(&copy.id, "Draft").unwrap();
    assert!(b.publish(&copy.id, "writer", None).unwrap_err().contains("newer"));
    assert_eq!(b.update_working_copy(&copy.id).unwrap().published.unwrap().id, third.id);
    assert!(b.publish(&copy.id, "writer", None).unwrap_err().contains("authorized"));
    assert!(b.is_publishable(&copy.id).unwrap());
}

#[test]
fn disconnected_writers_cannot_silently_select_a_branch() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = Nova::open(dir.path().join("alice")).unwrap();
    let mut b = Nova::open(dir.path().join("bob")).unwrap();
    let owner = a.generate_key("owner", None).unwrap();
    let writer = b.generate_key("writer", None).unwrap();
    let id = a.create_index("Shared").unwrap().id;
    let mut policy = PublishingPolicy::single(owner.public_key);
    policy.publish.keys.push(writer.public_key);
    let first = a.publish_signed(&id, &[("owner", None)], Some((None, policy))).unwrap();
    let server = a.serve_direct().unwrap();
    let addr = (std::net::Ipv4Addr::LOCALHOST, server.port).into();
    b.set_peers(vec![addr]);
    b.fetch(&first.id, Some(&first.signer), |_, _| {}).unwrap();
    let copy = b.update_working_copy(&first.id).unwrap();
    b.set_peers(vec![]);
    a.rename_index(&id, "Alice").unwrap();
    let ours = a.publish(&id, "owner", None).unwrap();
    b.rename_index(&copy.id, "Bob").unwrap();
    let theirs = b.publish(&copy.id, "writer", None).unwrap();
    let bs = b.serve_direct().unwrap();
    let other = (std::net::Ipv4Addr::LOCALHOST, bs.port).into();
    a.set_peers(vec![other]);
    assert!(a.update_working_copy(&id).err().unwrap().contains("Conflicting"));
    a.rename_index(&id, "Pending").unwrap();
    assert!(a.publish(&id, "owner", None).unwrap_err().contains("Conflicting"));
    assert_eq!(a.versions(&id).unwrap()[0].id, ours.id);
    assert!(a.version_diff(&id, &theirs.id).is_err());
    let mut reader = Nova::open(dir.path().join("reader")).unwrap();
    reader.set_peers(vec![addr, other]);
    assert!(reader.fetch(&first.id, Some(&first.signer), |_, _| {}).err().unwrap().contains("Conflicting"));
}

#[test]
fn encrypted_private_working_copy_preserves_access_and_entry_identity() {
    let dir = tempfile::tempdir().unwrap();
    let a = Nova::open(dir.path().join("alice")).unwrap();
    let mut b = Nova::open(dir.path().join("bob")).unwrap();
    let owner = a.generate_key("owner", None).unwrap();
    let writer = b.generate_key("writer", None).unwrap();
    let id = a
        .create_private_index(
            "Private",
            &crate::IndexKeys { peering: Some(crate::Secret::generate()), encryption: Some(crate::Secret::generate()) },
        )
        .unwrap()
        .id;
    let path = dir.path().join("private.txt");
    std::fs::write(&path, "private").unwrap();
    a.add_files(&id, std::slice::from_ref(&path), &Default::default()).unwrap();
    let mut policy = PublishingPolicy::single(owner.public_key);
    policy.publish.keys.push(writer.public_key);
    let first = a.publish_signed(&id, &[("owner", None)], Some((None, policy))).unwrap();
    a.remove_file(&id, 1).unwrap();
    let second = a.publish(&id, "owner", None).unwrap();
    let server = a.serve_direct().unwrap();
    b.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
    b.fetch(&a.invite(&id, true).unwrap(), Some(&first.signer), |_, _| {}).unwrap();
    let copy = b.update_working_copy(&first.id).unwrap();
    assert!(copy.peered && copy.encrypted);
    b.add_files(&copy.id, &[path], &Default::default()).unwrap();
    let third = b.publish(&copy.id, "writer", None).unwrap();
    assert_eq!(third.index_id, first.id);
    assert_eq!(third.prev, Some(second.id));
    assert_eq!(b.fetched_index(&third.id).unwrap().files[0].id, 2);
}

#[test]
fn refresh_replays_disjoint_edits_and_stops_on_the_same_entry() {
    let dir = tempfile::tempdir().unwrap();
    let a = Nova::open(dir.path().join("alice")).unwrap();
    let mut b = Nova::open(dir.path().join("bob")).unwrap();
    let owner = a.generate_key("owner", None).unwrap();
    let writer = b.generate_key("writer", None).unwrap();
    let id = a.create_index("Team").unwrap().id;
    let files = ["one", "two"].map(|name| {
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        path
    });
    a.add_files(&id, &files, &Default::default()).unwrap();
    let mut policy = PublishingPolicy::single(owner.public_key);
    policy.publish.keys.push(writer.public_key);
    let first = a.publish_signed(&id, &[("owner", None)], Some((None, policy))).unwrap();
    let server = a.serve_direct().unwrap();
    b.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
    b.fetch(&first.id, Some(&first.signer), |_, _| {}).unwrap();
    let copy = b.update_working_copy(&first.id).unwrap().id;
    let edit = |value: &str| serde_json::json!({"credit":value}).as_object().unwrap().clone();
    b.set_fields(&copy, 1, edit("Bob")).unwrap();
    a.set_fields(&id, 2, edit("Alice")).unwrap();
    let second = a.publish(&id, "owner", None).unwrap();
    assert_eq!(b.update_working_copy(&copy).unwrap().published.unwrap().id, second.id);
    assert_eq!(b.file(&copy, 1).unwrap().file.fields, edit("Bob"));
    assert_eq!(b.file(&copy, 2).unwrap().file.fields, edit("Alice"));
    assert_eq!(b.unpublished_changes(&copy, 0, 10).unwrap().changed, 1);
    a.set_fields(&id, 1, edit("Alice")).unwrap();
    a.publish(&id, "owner", None).unwrap();
    assert!(b.update_working_copy(&copy).err().unwrap().contains("both devices"));
    assert_eq!(b.versions(&copy).unwrap()[0].id, second.id);
    assert_eq!(b.file(&copy, 1).unwrap().file.fields, edit("Bob"));
}

#[test]
fn draft_permissions_are_local_editable_and_bound_to_first_publication() {
    let dir = tempfile::tempdir().unwrap();
    let n = Nova::open(dir.path()).unwrap();
    let owner = n.generate_key("owner", None).unwrap().public_key;
    let writer = n.generate_key("writer", None).unwrap().public_key;
    let original = PublishingPolicy::single(owner);
    let index = n.create_index_with_policy("Draft", &Default::default(), Some(original.clone())).unwrap();
    let id = &index.id;
    assert!(index.published.is_none());
    let mut edited = original.clone();
    edited.publish.keys.push(writer.clone());
    edited.normalize().unwrap();
    n.save_draft_policy(id, edited.clone()).unwrap();
    assert!(n.all_keys().unwrap().iter().any(|k| k.public() == writer && k.indexes.contains(&index.name)));
    assert!(n.publish_signed(id, &[("owner", None)], Some((None, original.clone()))).is_err());
    assert!(n.publish(id, "writer", None).is_err());
    assert!(n.indexes().unwrap()[0].published.is_none());
    let v = n.publish(id, "owner", None).unwrap();
    assert_eq!(v.seq, 0);
    assert!(n.save_draft_policy(id, original).is_err());
    assert_eq!(n.publishing_policy(id).unwrap(), Some(edited));
    n.rename_index(id, "Team").unwrap();
    assert_eq!(n.publish(id, "writer", None).unwrap().index_id, v.index_id);
}
