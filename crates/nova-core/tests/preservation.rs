use serde_json::json;
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
};
use tensorworks_nova::{protocol, replication::Policy, FetchOutcome, Nova, Published, SearchMode};
fn addr(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}
fn light(p: &Path, port: u16, v: &Published) -> Nova {
    let mut n = Nova::open(p).unwrap();
    n.set_peers(vec![addr(port)]);
    assert!(matches!(n.fetch_light(&v.id, Some(&v.signer)).unwrap(), FetchOutcome::Done { .. }));
    assert!(!p.join("fetched").exists());
    n
}
/// Bytes that no codec makes smaller, the same in every run.
fn noise(len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    data
}
fn dataset(base: &Path) -> (Nova, String, Published, Vec<u8>) {
    dataset_of(base, noise(6 * 1048576 + 119))
}
fn dataset_of(base: &Path, data: Vec<u8>) -> (Nova, String, Published, Vec<u8>) {
    let owner = Nova::open(base.join("pub")).unwrap();
    owner.generate_key("K", None).unwrap();
    let id = owner.create_index("Research").unwrap().id;
    let schema =
        serde_json::from_value(json!({"when":"date","taken":"timestamp","rating":"number","nested.value":"integer"}))
            .unwrap();
    owner.configure(&id, &protocol::Config { schema, depth: 1, ..Default::default() }).unwrap();
    for i in 1..=28 {
        let p = base.join(format!("file{i}.dat"));
        if i == 1 {
            fs::write(&p, &data).unwrap()
        } else {
            fs::write(&p, []).unwrap()
        }
        let fields = json!({"rating":i as f64+0.5,"when":format!("2025-02-{i:02}"),"tags":["example","New York"],
        "nested":[{"value":i},{"value":-1}],"taken":"2025-02-05T12:00:00+02:00","big":u64::MAX});
        owner.add_files(&id, &[p], fields.as_object().unwrap()).unwrap();
    }
    let v = owner.publish(&id, "K", None).unwrap();
    (owner, id, v, data)
}

#[test]
fn reconstruct_from_disjoint_volunteers_with_no_publisher() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, id, v, data) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let mut servers = vec![];
    let mut addresses = vec![];
    let mut chunks = 0;
    let mut metadata = 0;
    for i in 0..2 {
        let n = light(&base.join(format!("meta{i}")), server.port, &v);
        let prefixes = (i * 8..(i + 1) * 8).map(|j| format!("{j:x}")).collect();
        let status = n
            .replicate(&v.index_id, Policy { prefixes, content: false, budget: Some(400000), ..Default::default() })
            .unwrap();
        assert!(status.used <= 400000);
        metadata += status.metadata_held;
        let s = n.serve_direct().unwrap();
        addresses.push(addr(s.port));
        servers.push(s)
    }
    assert_eq!(metadata, 28);
    let hash = *blake3::hash(&data).as_bytes();
    for i in 0..4 {
        let n = light(&base.join(format!("bytes{i}")), server.port, &v);
        let prefixes =
            (i * 2..(i * 2 + 2).min(7)).map(|j| protocol::range_key(&hash, j * 1048576)[..6].to_string()).collect();
        let status = n
            .replicate(&v.index_id, Policy { prefixes, metadata: false, budget: Some(2300000), ..Default::default() })
            .unwrap();
        assert_eq!(status.metadata_held, 0);
        assert!(status.used <= 2300000);
        chunks += status.chunks_held;
        let s = n.serve_direct().unwrap();
        addresses.push(addr(s.port));
        servers.push(s);
    }
    assert_eq!(chunks, 7);
    drop(server);
    let mut reader = light(&base.join("reader"), servers[0].port, &v);
    reader.set_peers(addresses.clone());
    let query="when:2025-02-04..2025-02-24 rating>=10.5 taken=2025-02-05T10:00:00Z nested.value>=12 tags:\"New York\" big=18446744073709551615 sort:rating-desc";
    let expected = owner.search(Some(&id), query, 5, 2).unwrap();
    assert_eq!(expected.hits.iter().map(|h| h.file.id).collect::<Vec<_>>(), vec![22, 21, 20, 19, 18]);
    let missing = reader.search(None, query, 5, 2).unwrap();
    assert!(!missing.complete);
    for mode in [SearchMode::Distributed, SearchMode::Verify] {
        let page = reader.search_mode(Some(&v.index_id), query, 5, 2, mode).unwrap();
        assert_eq!(page.coverage[0].missing, 0);
        assert_eq!(page.complete, mode == SearchMode::Verify);
        assert_eq!(page.more, expected.more);
        assert_eq!(
            page.hits.iter().map(|h| &h.file).collect::<Vec<_>>(),
            expected.hits.iter().map(|h| &h.file).collect::<Vec<_>>()
        );
    }
    let file = reader.file(&v.index_id, 1).unwrap();
    reader.set_peers(addresses[..3].to_vec());
    assert!(reader.download(&file, &[], Some(&base.join("out")), |_| {}).is_err());
    assert!(!base.join("reader/files").join(format!("{}.download", hex::encode(hash))).exists());
    let part = fs::read_dir(base.join("out"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "nova-part"))
        .unwrap();
    assert_eq!(fs::metadata(&part).unwrap().len(), 2097152);
    let interrupted = reader.history().unwrap().remove(0).blocks.unwrap();
    assert_eq!(interrupted.counts(), tensorworks_nova::BlockGroup { total: 7, downloaded: 2, downloading: 0 });
    drop(reader);
    let mut reader = Nova::open(base.join("reader")).unwrap();
    let reopened = reader.history().unwrap().remove(0).blocks.unwrap();
    assert_eq!(reopened.id(), interrupted.id());
    assert_eq!(reopened.counts(), interrupted.counts());
    reader.set_peers(addresses.clone());
    let mut first = None;
    let mut job = None;
    let mut active = false;
    let mut previous = 0;
    let mut completions = 0;
    let got = reader
        .download(&file, &[], Some(&base.join("out")), |p| {
            first.get_or_insert(p.done);
            let map = p.blocks.unwrap();
            assert_eq!(*job.get_or_insert(map.id()), map.id());
            let counts = map.counts();
            assert_eq!(counts.total, 7);
            assert!(counts.downloading <= 4);
            active |= counts.downloading > 0;
            assert!(counts.downloaded + counts.downloading <= counts.total);
            assert!(p.done >= previous && p.done <= p.total);
            completions += usize::from(p.done == p.total);
            previous = p.done;
        })
        .unwrap();
    assert_eq!(first, Some(2097152));
    assert!(active);
    assert_eq!(completions, 1);
    assert_eq!(previous, data.len() as u64);
    let finished = reader.history().unwrap().remove(0).blocks.unwrap();
    assert_eq!(Some(finished.id()), job);
    assert_eq!(finished.counts(), tensorworks_nova::BlockGroup { total: 7, downloaded: 7, downloading: 0 });
    assert_eq!(fs::read(&got[0]).unwrap(), data);
    drop(servers.remove(1));
    let page = reader.search_mode(None, "", 100, 0, SearchMode::Distributed).unwrap();
    assert!(!page.complete && page.coverage[0].missing > 0 && page.hits.len() < 28);
    let again = Nova::open(base.join("meta1")).unwrap().serve_direct().unwrap();
    reader.set_peers(vec![addresses[0], addr(again.port)]);
    reader.fetch(&v.id, None, |_, _| {}).unwrap();
    assert_eq!(reader.search(None, "", 100, 0).unwrap().hits.len(), 28);
}

#[test]
fn budgets_deduplication_updates_and_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, id, v, data) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let n = light(&base.join("volunteer"), server.port, &v);
    let mut policy = Policy { budget: Some(2400000), metadata: false, ..Default::default() };
    let first = n.replicate(&v.id, policy.clone()).unwrap();
    assert!(first.limited && first.used <= 2400000 && first.chunks_held >= 2);
    let dir = n.directory().join("replicas").join(&v.id);
    let saved = || {
        fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|f| f.file_name().to_string_lossy().starts_with('r'))
            .map(|e| (e.file_name(), e.metadata().unwrap().modified().unwrap()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let prior = saved();
    owner.set_fields(&id, 1, json!({"when":"2025-02-16","rating":4.57}).as_object().unwrap().clone()).unwrap();
    let next = owner.publish(&id, "K", None).unwrap();
    n.fetch_light(&next.id, None).unwrap();
    let intermediary = n.serve_direct().unwrap();
    let mut late = Nova::open(base.join("late")).unwrap();
    late.set_peers(vec![addr(intermediary.port)]);
    late.follow_for_replication(&v.id, Some(&v.signer)).unwrap();
    assert_eq!(late.followed().unwrap()[0].version, next.id);
    let second = n.replicate(&v.id, policy.clone()).unwrap();
    assert_eq!(prior, saved());
    assert_eq!(first.chunks_held, second.chunks_held);
    policy.budget = None;
    let full = n.replicate(&v.id, policy.clone()).unwrap();
    assert_eq!(full.chunks_held, 7);
    let id2 = owner.create_index("Other").unwrap().id;
    owner.add_files(&id2, &[base.join("file1.dat")], &Default::default()).unwrap();
    let v2 = owner.publish(&id2, "K", None).unwrap();
    n.fetch_light(&v2.id, None).unwrap();
    n.replicate(&v2.id, policy.clone()).unwrap();
    let report = n.replication_status().unwrap();
    assert!(report.used < full.used + 500000);
    let split = n.preservation_breakdown().unwrap();
    assert_eq!(split.used, report.used);
    assert_eq!(split.datasets.len(), 2);
    let exclusive = split.datasets.iter().map(|s| s.used).sum::<u64>();
    assert!(exclusive < 500000, "shared file must not be charged twice");
    assert!(split.used - exclusive >= data.len() as u64);
    n.remove_replication(&v.id).unwrap();
    assert!(!dir.exists());
    let hit = n.file(&v2.id, 1).unwrap();
    let got = n.download(&hit, &[], Some(&base.join("downloads")), |_| {}).unwrap();
    n.replication_limit(Some(700000)).unwrap();
    assert!(n.replication_status().unwrap().used <= 700000);
    assert!(n.replication_limit(Some(1)).is_err());
    n.remove_replication(&v2.id).unwrap();
    assert_eq!(fs::read(&got[0]).unwrap(), data);
    assert!(!n.directory().join("files").join(hit.file.root.unwrap()).exists());
}

#[test]
fn corruption_stale_claims_redundancy_and_quota_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, _, v, data) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let a = light(&base.join("a"), server.port, &v);
    let b = light(&base.join("b"), server.port, &v);
    let all = Policy { budget: None, ..Default::default() };
    let small = Policy { budget: Some(1200000), ..Default::default() };
    for n in [&a, &b] {
        let result = n.replicate(&v.id, all.clone()).unwrap();
        assert_eq!((result.metadata_held, result.chunks_held), (28, 7));
    }
    let one = a.serve_direct().unwrap();
    let two = b.serve_direct().unwrap();
    let mut r = light(&base.join("reader"), server.port, &v);
    let root = *blake3::hash(&data).as_bytes();
    let dir = a.directory().join("replicas").join(&v.id);
    let key = format!("r{}", protocol::range_key(&root, 0));
    let range = dir.join(&key);
    let mut bytes = fs::read(&range).unwrap();
    bytes[99] ^= 1;
    fs::write(&range, bytes).unwrap();
    let bad_manifest =
        fs::read_dir(&dir).unwrap().flatten().find(|e| fs::read(e.path()).unwrap().first() == Some(&4)).unwrap().path();
    fs::write(&bad_manifest, b"damaged").unwrap();
    drop(server);
    r.set_peers(vec![addr(one.port)]);
    let partial = r.search_mode(Some(&v.id), "", 100, 0, SearchMode::Distributed).unwrap();
    assert!(!partial.complete && partial.coverage[0].missing > 0);
    r.set_peers(vec![addr(one.port), addr(two.port)]);
    let page = r.search_mode(Some(&v.id), "sort:rating", 100, 0, SearchMode::Distributed).unwrap();
    assert_eq!(page.hits.len(), 28);
    assert_eq!(page.coverage[0].missing, 0);
    let dest = base.join("out");
    let got = r.download(&page.hits[0], &[], Some(&dest), |_| {}).unwrap();
    assert_eq!(fs::read(&got[0]).unwrap(), data);
    drop(a);
    let mut a = Nova::open(base.join("a")).unwrap();
    a.set_peers(vec![addr(two.port)]);
    let fixed = a.replicate(&v.id, all.clone()).unwrap();
    assert_eq!(fixed.failed, 0);
    assert_eq!(fixed.chunks_held, 7);
    assert_eq!(fixed.metadata_held, 28);
    assert!(a.replicate(&v.id, Policy { budget: Some(1), ..all.clone() }).is_err());
    assert!(range.is_file());
    assert!(a.replicate(&v.id, Policy { prefixes: vec!["../".into()], ..all.clone() }).is_err());
    let trimmed = a.replicate(&v.id, small).unwrap();
    assert!(trimmed.limited && trimmed.used <= 1200000);
    assert!(trimmed.chunks_held < 7);
    let _ = a.replicate(&v.id, all).unwrap();
    drop(two);
    let mut reader = light(&base.join("fresh"), one.port, &v);
    reader.set_peers(vec![addr(one.port)]);
    assert!(reader.search_mode(None, "", 100, 0, SearchMode::Verify).unwrap().complete);
}

#[test]
fn the_percentage_only_grows_and_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, _, v, _) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let a = light(&base.join("a"), server.port, &v);
    let policy = Policy { budget: Some(100_000_000), ..Default::default() };
    let follow = |policy: &Policy| {
        let mut seen = vec![];
        let before = a.preserving().ended;
        let status = a.replicate_with_progress(&v.id, policy.clone(), |s| {
            assert_eq!(a.preserving().running.get(&v.id), Some(&s.percent));
            seen.push(s.percent);
        });
        let passes = a.preserving();
        assert!(passes.running.is_empty() && passes.ended > before);
        assert!(seen.is_sorted(), "{seen:?}");
        (seen, status.unwrap())
    };
    let kept = || a.replication_snapshot().unwrap().datasets.remove(0).percent;
    let (seen, status) = follow(&policy);
    // The allocation is far larger than the index.
    assert!(seen[0] < 5 && seen.iter().any(|n| (30..70).contains(n)), "{seen:?}");
    assert_eq!((status.percent, kept()), (100, 100));
    assert!(follow(&policy).0.iter().all(|n| *n == 100), "a repeat pass does not start over");
    // Records of older versions have no percentage.
    let file = a.directory().join("replicas").join(&v.id).join("policy.json");
    let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("percent").unwrap();
    fs::write(&file, old.to_string()).unwrap();
    assert_eq!(kept(), 100);
    // A full allocation is complete, however large the index is.
    let (_, small) = follow(&Policy { budget: Some(1_200_000), ..policy.clone() });
    assert!(small.limited && small.percent == 100);
    drop(server);
    let (_, alone) = follow(&policy);
    assert!(alone.failed > 0 && (1..100).contains(&alone.percent), "{alone:?}");
    assert_eq!(kept(), alone.percent);
}

#[test]
fn assignment_spreads_load_and_survives_interrupted_restarts() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, _, v, _) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let policy = Policy { metadata: false, budget: Some(1_200_000), ..Default::default() };
    let a = light(&base.join("a"), server.port, &v);
    let first = a.replicate(&v.id, policy.clone()).unwrap();
    assert!(first.limited && first.chunks_held > 0);
    let s = a.serve_direct().unwrap();
    let mut b = light(&base.join("b"), server.port, &v);
    b.set_peers(vec![addr(s.port), addr(server.port)]);
    let other = b.replicate(&v.id, policy.clone()).unwrap();
    assert!(other.chunks_held > 0);
    let chunks = |n: &Nova| {
        fs::read_dir(n.directory().join("replicas").join(&v.id))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with('r') && e.metadata().unwrap().len() > 1000000)
            .map(|e| e.file_name())
            .collect::<Vec<_>>()
    };
    assert_eq!(chunks(&a).len(), 1);
    assert_eq!(chunks(&b).len(), 1);
    assert_ne!(chunks(&a), chunks(&b));
    drop(s);
    drop(server);
    b.set_peers(vec![]);
    let interrupted = b.replicate(&v.id, Policy { budget: None, ..policy.clone() }).unwrap();
    assert!(interrupted.failed > 0);
    drop(b);
    let again = owner.serve_direct().unwrap();
    let mut b = Nova::open(base.join("b")).unwrap();
    b.set_peers(vec![addr(again.port)]);
    let saved = b.replication_status().unwrap().datasets.remove(0);
    assert!(saved.policy.budget.is_none());
    assert_eq!(b.replicate(&v.id, saved.policy).unwrap().chunks_held, 7);
}

#[test]
fn signed_forks_invalid_types_and_stable_pagination() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, id, v, _) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let r = light(&base.join("r"), server.port, &v);
    let record = owner.directory().join("indexes").join(format!("{id}.published.json"));
    let genesis = fs::read(&record).unwrap();
    assert!(owner.set_fields(&id, 1, json!({"when":"2025-02-29"}).as_object().unwrap().clone()).is_err());
    assert!(owner.set_fields(&id, 1, json!({"rating":"7"}).as_object().unwrap().clone()).is_err());
    owner.rename_index(&id, "Branch").unwrap();
    let a = owner.publish(&id, "K", None).unwrap();
    r.fetch_light(&a.id, None).unwrap();
    assert!(r.search_at(Some(&v.id), "", 10, 10, SearchMode::Distributed, Some(&v.id)).is_err());
    fs::write(&record, genesis).unwrap();
    owner.rename_index(&id, "Other branch").unwrap();
    owner.publish(&id, "K", None).unwrap();
    owner.rename_index(&id, "Another branch").unwrap();
    let fork = owner.publish(&id, "K", None).unwrap();
    assert!(r.fetch_light(&fork.id, None).is_err());
    assert_eq!(r.followed().unwrap()[0].version, a.id);
    let result = owner.search(Some(&id), "big>18446744073709551614 sort:big-desc", 5, 5).unwrap();
    assert_eq!(result.hits.iter().map(|h| h.file.id).collect::<Vec<_>>(), vec![6, 7, 8, 9, 10]);
    assert_eq!(owner.search(Some(&id), "nested.value:0..0", 10, 0).unwrap().hits.len(), 0);
}

#[test]
fn capped_drives_survive_restart_and_serve_without_the_publisher() {
    use tensorworks_nova::replication::PreservationLocation;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    #[cfg(target_os = "linux")]
    let other = tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir()).unwrap();
    #[cfg(not(target_os = "linux"))]
    let other = tempfile::tempdir().unwrap();
    let (owner, _, v, data) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let profile = base.join("volunteer");
    let volunteer = light(&profile, server.port, &v);
    let mut a = PreservationLocation { path: base.join("small"), limit: Some(1800000) };
    let mut b = PreservationLocation { path: other.path().join("large"), limit: Some(2500000) };
    volunteer.set_preservation_locations(&[a.clone(), b.clone()]).unwrap();
    let policy = Policy { budget: None, ..Default::default() };
    let limited = volunteer.replicate(&v.id, policy.clone()).unwrap();
    assert!(limited.limited && limited.chunks_held < 7);
    let usage = volunteer.preservation_usage().unwrap();
    for u in &usage {
        assert!((1..=u.location.limit.unwrap()).contains(&u.used.unwrap()));
    }
    let local = profile.join("replicas").join(&v.id);
    assert!(local.join("policy.json").is_file());
    assert_eq!(fs::read_dir(&local).unwrap().count(), 1);

    b.limit = Some(9000000);
    volunteer.set_preservation_locations(&[a.clone(), b.clone()]).unwrap();
    let full = volunteer.replicate(&v.id, policy).unwrap();
    assert_eq!((full.metadata_held, full.chunks_held), (28, 7));
    let id = owner.create_index("Another").unwrap().id;
    owner.add_files(&id, &[base.join("file1.dat")], &Default::default()).unwrap();
    let v2 = owner.publish(&id, "K", None).unwrap();
    volunteer.fetch_light(&v2.id, None).unwrap();
    volunteer.replicate(&v2.id, Policy::default()).unwrap();
    assert!(volunteer.replication_status().unwrap().used < full.used + 500000);
    drop(server);
    drop(volunteer);
    let volunteer = Nova::open(&profile).unwrap();
    let host = volunteer.serve_direct().unwrap();
    let reader = light(&base.join("reader"), host.port, &v);
    let results = reader.search_mode(Some(&v.id), "rating>=1", 50, 0, SearchMode::Verify).unwrap();
    assert!(results.complete);
    assert_eq!(results.hits.len(), 28);
    let hit = reader.file(&v.id, 1).unwrap();
    let paths = reader.download(&hit, &[], Some(&base.join("out")), |_| {}).unwrap();
    assert_eq!(fs::read(&paths[0]).unwrap(), data);

    let offline = base.join("unmounted");
    fs::rename(&a.path, &offline).unwrap();
    fs::create_dir(&a.path).unwrap();
    assert_eq!(volunteer.preservation_usage().unwrap()[0].used, None);
    assert!(volunteer.replication_limit(Some(500000)).is_err());
    assert!(volunteer.replicate(&v.id, Policy::default()).is_err());
    assert!(volunteer.remove_replication(&v.id).is_err());
    assert_eq!(fs::read_dir(&a.path).unwrap().count(), 0);
    fs::remove_dir(&a.path).unwrap();
    fs::rename(offline, &a.path).unwrap();

    a.limit = Some(0);
    volunteer.set_preservation_locations(&[a.clone(), b.clone()]).unwrap();
    let usage = volunteer.preservation_usage().unwrap();
    assert_eq!(usage[0].used, Some(0));
    assert!(usage[1].used.unwrap() < 7000000);
    fs::write(b.path.join("keep.txt"), "mine").unwrap();
    volunteer.set_preservation_locations(std::slice::from_ref(&b)).unwrap();
    volunteer.remove_replication(&v.id).unwrap();
    let file = volunteer.file(&v2.id, 1).unwrap();
    let paths = volunteer.download(&file, &[], Some(&base.join("copies")), |_| {}).unwrap();
    assert_eq!(fs::read(&paths[0]).unwrap(), data);
    volunteer.replication_limit(Some(500000)).unwrap();
    assert!(volunteer.replication_status().unwrap().used <= 500000);
    volunteer.remove_replication(&v2.id).unwrap();
    assert_eq!(volunteer.preservation_usage().unwrap()[0].used, Some(0));
    assert_eq!(fs::read(b.path.join("keep.txt")).unwrap(), b"mine");
}

#[test]
fn location_changes_preserve_existing_objects_and_reject_impossible_moves() {
    use tensorworks_nova::replication::PreservationLocation;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, _, v, _) = dataset(base);
    let server = owner.serve_direct().unwrap();
    let n = light(&base.join("volunteer"), server.port, &v);
    n.replicate(&v.id, Policy::default()).unwrap();
    let initial = n.preservation_usage().unwrap().remove(0);
    let original = initial.location.path.join(&v.id);
    let names =
        || fs::read_dir(&original).unwrap().flatten().map(|e| e.file_name()).collect::<std::collections::BTreeSet<_>>();
    let before = names();
    assert!(before.len() > 30);
    let mut location = PreservationLocation { path: base.join("drive"), limit: Some(2200000) };
    assert!(n.set_preservation_locations(&[]).is_err());
    assert!(n.set_preservation_locations(&[location.clone(), location.clone()]).is_err());
    assert!(n.set_preservation_locations(std::slice::from_ref(&location)).is_err());
    assert_eq!(names(), before);
    assert_eq!(fs::read_dir(&location.path).unwrap().count(), 0);
    assert_eq!(n.preservation_usage().unwrap()[0].location, initial.location);
    location.limit = None;
    let cancel = tensorworks_nova::DownloadCancel::new();
    let mut seen = vec![];
    let to = std::slice::from_ref(&location);
    let stopped = n.move_preservation(to, &[], &cancel, &mut |done, total| {
        seen.push((done, total));
        if done * 2 > total {
            cancel.cancel();
        }
    });
    assert_eq!(stopped.unwrap_err(), tensorworks_nova::DOWNLOAD_CANCELLED);
    assert_eq!((names(), fs::read_dir(&location.path).unwrap().count()), (before.clone(), 0));
    assert_eq!(n.preservation_usage().unwrap()[0].location, initial.location);
    assert!(seen.len() > 1 && seen.is_sorted() && seen.last().unwrap().0 < seen[0].1);
    seen.clear();
    n.move_preservation(to, &[], &Default::default(), &mut |done, total| seen.push((done, total))).unwrap();
    assert_eq!(*seen.last().unwrap(), (initial.used.unwrap(), initial.used.unwrap()), "every object counts once");
    assert_eq!(names().len(), 1);
    // Another limit moves nothing.
    seen.clear();
    location.limit = Some(1 << 40);
    let to = std::slice::from_ref(&location);
    n.move_preservation(to, &[], &Default::default(), &mut |done, total| seen.push((done, total))).unwrap();
    assert!(seen.is_empty());
    assert_eq!(n.preservation_usage().unwrap()[0].used, initial.used);
    n.set_preservation_locations(&[initial.location]).unwrap();
    assert_eq!(names(), before);
}

#[test]
fn removing_a_contribution_ends_its_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let (owner, _, v, _) = dataset(tmp.path());
    let server = owner.serve_direct().unwrap();
    let n = std::sync::Arc::new(light(&tmp.path().join("volunteer"), server.port, &v));
    let (began, start) = std::sync::mpsc::channel();
    let (worker, id) = (n.clone(), v.id.clone());
    let pass = std::thread::spawn(move || {
        worker.replicate_with_progress(&id, Policy::default(), |_| {
            let _ = began.send(());
            std::thread::sleep(std::time::Duration::from_millis(100));
        })
    });
    start.recv().unwrap();
    n.remove_replication(&v.id).unwrap();
    assert_eq!(pass.join().unwrap().unwrap_err(), tensorworks_nova::replication::STOPPED);
    assert!(n.replication_snapshot().unwrap().datasets.is_empty());
    assert!(!n.directory().join("replicas").join(&v.id).exists());
    // It can be preserved again.
    assert_eq!(n.replicate(&v.id, Policy::default()).unwrap().failed, 0);
}

#[test]
fn copies_are_kept_and_passed_on_compressed() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let words = (0..).flat_map(|i: u32| format!("{i} squared is {}. ", u64::from(i).pow(2)).into_bytes());
    let (owner, _, v, data) = dataset_of(base, words.take(6 * 1048576 + 119).collect());
    let server = owner.serve_direct().unwrap();
    let all = Policy { budget: None, ..Default::default() };
    let ranges = |n: &Nova| -> Vec<Vec<u8>> {
        let files = fs::read_dir(n.directory().join("replicas").join(&v.id)).unwrap().flatten();
        let ranges = files.filter(|e| e.file_name().to_string_lossy().starts_with('r'));
        ranges.map(|e| fs::read(e.path()).unwrap()).collect()
    };
    let bytes = |n: &Nova| ranges(n).iter().map(Vec::len).sum::<usize>();

    let plain = light(&base.join("plain"), server.port, &v);
    plain.set_compression(false).unwrap();
    let before = plain.replicate(&v.id, all.clone()).unwrap();
    assert!(bytes(&plain) > data.len() && ranges(&plain).iter().all(|r| r[0] == 0));
    let a = light(&base.join("a"), server.port, &v);
    let packed = a.replicate(&v.id, all.clone()).unwrap();
    assert_eq!((packed.chunks_held, packed.failed), (7, 0));
    // The last range is short and fits into one disk block either way.
    assert_eq!(ranges(&a).iter().filter(|r| r[0] == 1).count(), 6);
    assert!(packed.used * 2 < before.used, "{} of {}", packed.used, before.used);

    // More of an index fits into the same space.
    let small = Policy { budget: Some(2_400_000), metadata: false, ..Default::default() };
    let full = light(&base.join("full"), server.port, &v);
    full.set_compression(false).unwrap();
    let few = full.replicate(&v.id, small.clone()).unwrap();
    let many = light(&base.join("many"), server.port, &v).replicate(&v.id, small).unwrap();
    // The last range is tiny and fits either way.
    assert!(few.limited && few.chunks_held <= 3 && many.chunks_held >= 5, "{} {}", few.chunks_held, many.chunks_held);

    // Every mix of copies and readers works without the publisher, also ones from before compression.
    drop(server);
    for (holder, takes) in [(&a, true), (&a, false), (&plain, true), (&plain, false)] {
        let s = holder.serve_direct().unwrap();
        let name = format!("reader-{takes}-{}", s.port);
        let reader = light(&base.join(&name), s.port, &v);
        reader.set_compression(takes).unwrap();
        let hit = reader.search_mode(None, "sort:rating", 1, 0, SearchMode::Distributed).unwrap().hits.remove(0);
        let got = reader.download(&hit, &[], Some(&base.join(name + "-out")), |_| {}).unwrap();
        assert!(fs::read(&got[0]).unwrap() == data);
        // Volunteers fill up from each other, whatever each prefers.
        let next = light(&base.join(format!("next-{takes}-{}", s.port)), s.port, &v);
        next.set_compression(takes).unwrap();
        assert_eq!(next.replicate(&v.id, all.clone()).unwrap().chunks_held, 7);
        assert_eq!(bytes(&next) < data.len(), takes);
    }
    // A repeat pass verifies compressed copies and does not write them again.
    let kept = a.replicate(&v.id, all).unwrap();
    assert_eq!((kept.used, kept.chunks_held, kept.failed), (packed.used, 7, 0));
}

#[test]
fn initial_preservation_stays_on_the_chosen_drive_after_downloads_move() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let (owner, _, v, _) = dataset_of(base, noise(80_000));
    let server = owner.serve_direct().unwrap();
    let profile = base.join("reader");
    let reader = light(&profile, server.port, &v);
    let drive = base.join("downloads");
    reader.set_downloads_dir(Some(&drive)).unwrap();
    assert_eq!(reader.preservation_usage().unwrap()[0].location.path, drive);
    let status = reader.replicate(&v.id, Policy::default()).unwrap();
    assert!(status.chunks_held > 0);
    let policy = profile.join("replicas").join(&v.id);
    assert_eq!(fs::read_dir(policy).unwrap().count(), 1);
    reader.set_downloads_dir(Some(&base.join("other"))).unwrap();
    drop(reader);
    let reader = Nova::open(profile).unwrap();
    let usage = reader.preservation_usage().unwrap().remove(0);
    assert_eq!(usage.location.path, drive);
    assert!(usage.used.unwrap() > 0);
}
