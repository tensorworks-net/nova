use serde_json::json;
use std::fs;
use tempfile::tempdir;
use tensorworks_nova::{DownloadLocation, FetchOutcome, Nova, BITTORRENT};

#[test]
fn download_locations_round_trip_and_reject_invalid_edits_together() {
    let dir = tempdir().unwrap();
    let profile = dir.path().join("profile");
    let node = Nova::open(&profile).unwrap();
    let inbox = dir.path().join("Inbox");
    let archive = dir.path().join("Archive");
    node.set_downloads_dir(Some(&inbox)).unwrap();
    node.set_extension(BITTORRENT, true).unwrap();
    let mut locations = node.download_locations().unwrap();
    assert_eq!(locations, [DownloadLocation { path: inbox.clone(), alias: String::new() }]);
    locations.push(DownloadLocation { path: archive.clone(), alias: "Maps & photos".into() });
    node.set_download_locations(&locations).unwrap();
    assert!(archive.is_dir());
    locations.swap(0, 1);
    node.set_download_locations(&locations).unwrap();
    drop(node);
    let node = Nova::open(&profile).unwrap();
    assert_eq!(node.downloads_dir().unwrap(), archive);
    assert_eq!(node.download_locations().unwrap(), locations);
    assert_eq!(locations[0].label(), "Maps & photos");
    assert_eq!(locations[1].label(), inbox.to_string_lossy());
    assert!(node.extensions().unwrap().iter().any(|e| e.id == BITTORRENT && e.enabled));
    assert!(node.set_download_locations(&[]).is_err());
    let file = dir.path().join("not-a-folder");
    fs::write(&file, "existing").unwrap();
    for extra in [
        DownloadLocation { path: inbox.join("."), alias: "Duplicate".into() },
        DownloadLocation { path: "relative".into(), alias: String::new() },
        DownloadLocation { path: file.clone(), alias: String::new() },
        DownloadLocation { path: dir.path().join("other"), alias: " Maps & photos ".into() },
    ] {
        let mut bad = locations.clone();
        bad.swap(0, 1);
        bad.push(extra);
        assert!(node.set_download_locations(&bad).is_err());
        assert_eq!(node.download_locations().unwrap(), locations);
    }
    fs::write(inbox.join("old.txt"), "kept").unwrap();
    node.set_download_locations(&locations[..1]).unwrap();
    assert_eq!(node.download_locations().unwrap(), locations[..1]);
    assert!(inbox.join("old.txt").is_file());
}

#[test]
fn downloaded_paths_follow_exact_rows_across_restarts_and_history_clear() {
    let base = tempdir().unwrap();
    let profile = base.path().join("profile");
    let node = Nova::open(&profile).unwrap();
    let out = base.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::write(out.join("same.txt"), b"old").unwrap();
    let input = base.path().join("same.txt");
    let mut hits = Vec::new();
    for name in ["One", "Two"] {
        let index = node.create_index(name).unwrap();
        fs::write(&input, name).unwrap();
        node.add_files(&index.id, std::slice::from_ref(&input), &Default::default()).unwrap();
        hits.push(node.file(&index.id, 1).unwrap());
    }
    assert_eq!(node.download_paths(&hits).unwrap(), [None, None]);
    let path = node.download(&hits[0], &[], Some(&out), |_| {}).unwrap().remove(0);
    assert_eq!(path, out.join("same (1).txt"));
    node.clear_history(&[]).unwrap();
    node.set_downloads_dir(Some(&base.path().join("other"))).unwrap();
    drop(node);
    let node = Nova::open(&profile).unwrap();
    assert_eq!(node.download_paths(&hits).unwrap(), [Some(path.clone()), None]);
    let cancel = tensorworks_nova::DownloadCancel::new();
    let result = node.download_cancellable(&hits[0], &[], None, &cancel, |_| cancel.cancel(), |_, _| panic!());
    assert_eq!(result.unwrap_err(), tensorworks_nova::DOWNLOAD_CANCELLED);
    assert_eq!(node.download_paths(&hits).unwrap(), [Some(path.clone()), None]);
    assert!(node.history().unwrap()[0].blocks.is_none());
    fs::remove_file(path).unwrap();
    assert_eq!(node.download_paths(&hits).unwrap(), [None, None]);
}

#[test]
fn cancelled_peer_download_keeps_only_resumable_ranges_and_retry_completes() {
    let base = tempdir().unwrap();
    let owner = Nova::open(base.path().join("owner")).unwrap();
    let index = owner.create_index("Shared").unwrap();
    let input = base.path().join("sample.bin");
    let bytes = vec![42u8; 20 * 1024 * 1024];
    fs::write(&input, &bytes).unwrap();
    owner.add_files(&index.id, &[input], &Default::default()).unwrap();
    let hit = owner.file(&index.id, 1).unwrap();
    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(base.path().join("reader")).unwrap();
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    let out = base.path().join("out");
    let cancel = tensorworks_nova::DownloadCancel::new();
    let result = reader.download_cancellable(
        &hit,
        &[],
        Some(&out),
        &cancel,
        |p| {
            if p.done >= p.total * 3 / 4 {
                cancel.cancel();
            }
        },
        |_, _| panic!("cancelled job exported a file"),
    );
    assert_eq!(result.unwrap_err(), tensorworks_nova::DOWNLOAD_CANCELLED);
    assert!(!out.join("sample.bin").exists());
    let history = reader.history().unwrap();
    assert_eq!(history[0].error.as_deref(), Some(tensorworks_nova::DOWNLOAD_CANCELLED));
    let blocks = history[0].blocks.as_ref().unwrap();
    let saved = blocks.counts().downloaded * blocks.block_bytes();
    assert!(saved > 0 && saved < hit.file.size);
    assert_eq!(reader.download_paths(std::slice::from_ref(&hit)).unwrap(), [None]);
    let mut first = None;
    let complete = reader
        .download(&hit, &[], Some(&out), |p| {
            first.get_or_insert(p.done);
        })
        .unwrap();
    assert_eq!(first, Some(saved));
    assert_eq!(fs::read(&complete[0]).unwrap(), bytes);
    assert_eq!(reader.download_paths(&[hit]).unwrap(), [Some(complete[0].clone())]);
}

#[test]
fn native_downloads_are_served_in_place_even_after_relocation_and_restart() {
    use tensorworks_nova::TransferChange;
    let temp = tempdir().unwrap();
    let base = temp.path();
    let owner = Nova::open(base.join("owner")).unwrap();
    let index = owner.create_index("Shared").unwrap();
    let input = base.join("sample");
    let data = vec![23; 2_500_000];
    fs::write(&input, &data).unwrap();
    owner.add_files(&index.id, &[input], &Default::default()).unwrap();
    let hit = owner.file(&index.id, 1).unwrap();
    let profile = base.join("reader");
    let mut reader = Nova::open(&profile).unwrap();
    let out = base.join("out");
    reader.set_downloads_dir(Some(&out)).unwrap();
    let server = owner.serve_direct().unwrap();
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    let path = reader.download(&hit, &[], None, |_| {}).unwrap().remove(0);
    drop(server);
    let object = profile.join("files").join(hit.file.root.as_ref().unwrap());
    assert!(!object.exists());
    let dest = base.join("moved");
    fs::create_dir(&dest).unwrap();
    reader.change_transfer(&reader.transfer_at(&path).unwrap(), &TransferChange::SetLocation(dest.clone())).unwrap();
    assert!(!path.exists());
    drop(reader);
    let reader = Nova::open(&profile).unwrap();
    let server = reader.serve_direct().unwrap();
    let mut third = Nova::open(base.join("third")).unwrap();
    third.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    let copy = third.download(&hit, &[], Some(&base.join("copy")), |_| {}).unwrap();
    assert_eq!(fs::read(&copy[0]).unwrap(), data);
    assert!(!object.exists());
    let target = reader.transfer_at(&dest.join("sample")).unwrap();
    reader.change_transfer(&target, &TransferChange::Delete { files: true }).unwrap();
    assert!(!dest.join("sample").exists());
    assert!(!object.with_extension("locations").exists());
    assert!(!object.with_extension("obao").exists());
    assert!(reader.download(&hit, &[], Some(&out), |_| {}).is_err());
}

#[test]
fn upload_and_download_limits_pace_transfers() {
    use tensorworks_nova::Bandwidth;
    let base = tempdir().unwrap();
    let owner = Nova::open(base.path().join("owner")).unwrap();
    let index = owner.create_index("Shared").unwrap();
    let mut hits = vec![];
    for (i, name) in ["free.bin", "down.bin", "up.bin", "reset.bin"].iter().enumerate() {
        let input = base.path().join(name);
        // Limits count what goes over the line, so take bytes that do not shrink.
        let mut data = vec![0; 3_000_000];
        blake3::Hasher::new().update(name.as_bytes()).finalize_xof().fill(&mut data);
        fs::write(&input, data).unwrap();
        owner.add_files(&index.id, &[input], &Default::default()).unwrap();
        hits.push(owner.file(&index.id, i as u64 + 1).unwrap());
    }
    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(base.path().join("reader")).unwrap();
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    let take = |hit| {
        let start = std::time::Instant::now();
        reader.download(hit, &[], Some(&base.path().join("out")), |_| {}).unwrap();
        start.elapsed().as_secs_f64()
    };
    let free = take(&hits[0]);
    reader.set_bandwidth(Bandwidth { download: Some(1_000_000), upload: None }).unwrap();
    let down = take(&hits[1]);
    reader.set_bandwidth(Bandwidth::default()).unwrap();
    // Each lane now waits longer for its range than the four seconds a silent peer gets.
    owner.set_bandwidth(Bandwidth { download: None, upload: Some(400_000) }).unwrap();
    let up = take(&hits[2]);
    owner.set_bandwidth(Bandwidth::default()).unwrap();
    let reset = take(&hits[3]);
    assert!(free < 2.0 && reset < 2.0, "free {free}, reset {reset}");
    // The caps require at least 3 s and 7.5 s, allowing for the last block in flight.
    assert!(down >= 2.7 && up >= 7.0, "down {down}, up {up}");
    if cfg!(target_os = "macos") {
        // Timer coalescing affects both transfers. Compare the two rates on
        // the same host and keep an overall deadline for the slower direction.
        assert!(up > 1.5 * down && up < 15.0, "down {down}, up {up}");
    } else {
        assert!(down < 5.0 && up < 10.5, "down {down}, up {up}");
    }
}

#[test]
fn offline_search_pages_span_indexes_and_treat_filters_literally() {
    let dir = tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    assert!(node.peer_id().is_none());
    let beta = node.create_index("Beta").unwrap();
    let alpha = node.create_index("Alpha").unwrap();
    let file = dir.path().join("debian desktop.iso");
    fs::write(&file, b"data").unwrap();
    let fields = json!({"tags":["LTS","dev"],"arch":"arm64","build":"1_20%","notes":"client release"});
    for i in [&beta, &alpha] {
        node.add_files(&i.id, std::slice::from_ref(&file), fields.as_object().unwrap()).unwrap();
    }
    let q = "deb rel tags:lt arch:ARM build:1_20%";
    let a = node.search(None, q, 1, 0).unwrap();
    assert!(a.more);
    assert_eq!(a.hits[0].index_id, alpha.id);
    let b = node.search(None, q, 1, 1).unwrap();
    assert!(!b.more);
    assert_eq!(b.hits[0].index_id, beta.id);
    assert_eq!(node.search(Some(&alpha.id), "", 100, 0).unwrap().hits.len(), 1);
    assert!(node.search(None, "build:1%", 10, 0).unwrap().hits.is_empty());
    assert!(node.search(None, "unknown:thing", 10, 0).unwrap().hits.is_empty());
    assert!(node.search(Some("../../bad"), "", 10, 0).is_err());
    assert!(node.search(None, "", 0, 0).is_err());
    node.add_files(&alpha.id, &[file], json!({"rating":[1.5]}).as_object().unwrap()).unwrap();
    assert_eq!(node.search(None, "rating>=1.5", 10, 0).unwrap().hits.len(), 1);
    node.remove_file(&alpha.id, 1).unwrap();
    assert!(node.file(&alpha.id, 1).is_err());
    node.delete_index(&alpha.id).unwrap();
    assert_eq!(node.indexes().unwrap().len(), 1);
}

#[test]
fn pinned_trust_repair_download_and_persistent_history() {
    let root = tempdir().unwrap();
    let publisher = Nova::open(root.path().join("publisher")).unwrap();
    let key = publisher.generate_key("publisher", None).unwrap();
    assert!(publisher.generate_key("publisher", None).is_err());
    assert_eq!(publisher.keys().unwrap()[0].public_key, key.public_key);
    let index = publisher.create_index("Shared").unwrap();
    let input = root.path().join("sample.bin");
    let bytes = vec![12u8; 90_000];
    fs::write(&input, &bytes).unwrap();
    publisher.add_files(&index.id, &[input], &Default::default()).unwrap();
    let version = publisher.publish(&index.id, &key.name, None).unwrap();

    let dir = root.path().join("reader");
    let reader = Nova::open(&dir).unwrap();
    for item in fs::read_dir(publisher.directory().join("files")).unwrap() {
        let item = item.unwrap();
        fs::copy(item.path(), dir.join("files").join(item.file_name())).unwrap();
    }
    for approval in [None, Some("wrong key")] {
        let result = reader.fetch(&version.id, approval, |_, _| {}).unwrap();
        assert!(matches!(result,FetchOutcome::NeedsTrust{signer,..} if signer==key.public_key));
        assert!(reader.followed().unwrap().is_empty());
    }
    assert!(matches!(reader.fetch(&version.id, Some(&key.public_key), |_, _| {}).unwrap(), FetchOutcome::Done { .. }));
    let db = dir.join("fetched").join(format!("{}.sqlite", version.id));
    fs::write(&db, b"damaged").unwrap();
    let page = reader.search(Some(&version.index_id), "sample", 1, 0).unwrap();
    let hit = &page.hits[0];
    assert_eq!(hit.version.as_ref(), Some(&version.id));
    let downloads = root.path().join("saved");
    for name in ["sample.bin", "sample (1).bin"] {
        let paths = reader.download(hit, &[], Some(&downloads), |_| {}).unwrap();
        assert_eq!(paths, vec![downloads.join(name)]);
        assert_eq!(fs::read(&paths[0]).unwrap(), bytes);
    }
    drop(reader);
    let reader = Nova::open(&dir).unwrap();
    assert_eq!(reader.history().unwrap().len(), 3);
    reader.clear_history(&[]).unwrap();
    assert_eq!(fs::read(downloads.join("sample.bin")).unwrap(), bytes);
    assert!(reader.history().unwrap().is_empty());
    reader.unfollow(&version.index_id).unwrap();
    assert!(reader.followed().unwrap().is_empty());
}

#[test]
fn disabled_torrent_import_is_local_and_explicit() {
    let dir = tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    let i = node.create_index("Torrents").unwrap();
    let path = dir.path().join("example.torrent");
    fs::write(&path, b"d4:infod6:lengthi12e4:name7:example12:piece lengthi16384e6:pieces20:01234567890123456789ee")
        .unwrap();
    node.set_extension(BITTORRENT, false).unwrap();
    assert!(node.import_torrents(&i.id, std::slice::from_ref(&path), &Default::default()).is_err());
    node.set_extension(BITTORRENT, true).unwrap();
    assert_eq!(node.import_torrents(&i.id, &[path], &Default::default()).unwrap().added, 1);
    let hit = node.file(&i.id, 1).unwrap();
    assert!(!hit.file.is_folder());
    node.set_extension(BITTORRENT, false).unwrap();
    assert!(node.download(&hit, &[], Some(dir.path()), |_| {}).unwrap_err().contains("Enable"));
    assert!(!dir.path().join("torrents").exists());
}

#[test]
fn stale_selection_cannot_remove_a_replacement() {
    let root = tempdir().unwrap();
    let node = Nova::open(root.path()).unwrap();
    let other = Nova::open(root.path()).unwrap();
    let index = node.create_index("Work").unwrap();
    let file = root.path().join("notes.txt");
    fs::write(&file, b"original").unwrap();
    node.add_files(&index.id, std::slice::from_ref(&file), &Default::default()).unwrap();
    let original = node.file(&index.id, 1).unwrap();
    other.remove_file(&index.id, 1).unwrap();
    fs::write(&file, b"replacement").unwrap();
    other.add_files(&index.id, &[file], &Default::default()).unwrap();
    assert!(node.remove_selected(&original).is_err());
    assert!(node.file(&index.id, 1).is_err());
    assert_ne!(node.file(&index.id, 2).unwrap().file.root, original.file.root);
    let corrupt = node.create_index("Broken").unwrap();
    fs::write(corrupt.path, b"bad data").unwrap();
    let results = node.search(None, "", 10, 0).unwrap();
    assert_eq!(results.hits.len(), 1);
    assert_eq!(results.warnings.len(), 1);
    assert!(node.search(Some(&corrupt.id), "", 10, 0).is_err());
}

#[test]
fn download_location_persists_and_explicit_destinations_take_precedence() {
    let root = tempdir().unwrap();
    let profile = root.path().join("profile");
    let node = Nova::open(&profile).unwrap();
    let index = node.create_index("Photos").unwrap();
    let input = root.path().join("picture.bin");
    fs::write(&input, b"picture").unwrap();
    node.add_files(&index.id, std::slice::from_ref(&input), &Default::default()).unwrap();
    node.set_extension(BITTORRENT, true).unwrap();
    assert_eq!(node.downloads_dir().unwrap(), node.default_downloads_dir());
    let saved = root.path().join("Zoë downloads").join("new");
    node.set_downloads_dir(Some(&saved)).unwrap();
    assert_eq!(fs::read_dir(&saved).unwrap().count(), 0);
    node.set_new_peer_id_on_start(true).unwrap();
    drop(node);

    let node = Nova::open(&profile).unwrap();
    assert!(node.set_downloads_dir(Some(&input)).is_err());
    assert!(node.set_downloads_dir(Some(std::path::Path::new("relative"))).is_err());
    assert_eq!(node.downloads_dir().unwrap(), saved);
    let hit = node.file(&index.id, 1).unwrap();
    let paths = node.download(&hit, &[], None, |_| {}).unwrap();
    assert_eq!(paths, [saved.join("picture.bin")]);
    let other = root.path().join("override");
    assert_eq!(node.download(&hit, &[], Some(&other), |_| {}).unwrap(), [other.join("picture.bin")]);
    assert_eq!(node.downloads_dir().unwrap(), saved);

    node.set_downloads_dir(None).unwrap();
    assert_eq!(node.downloads_dir().unwrap(), node.default_downloads_dir());
    assert!(node.extensions().unwrap().iter().any(|e| e.id == BITTORRENT && e.enabled));
    assert!(node.history().unwrap().iter().any(|row| row.path.as_ref() == paths.first()));
    assert_eq!(fs::read(&paths[0]).unwrap(), b"picture");
}

#[test]
fn a_suspended_peer_download_resumes_committed_blocks_with_one_history_entry() {
    use tensorworks_nova::{DownloadCancel, Turn};
    let base = tempdir().unwrap();
    let owner = Nova::open(base.path().join("owner")).unwrap();
    let index = owner.create_index("Shared").unwrap();
    let input = base.path().join("sample.bin");
    let bytes = vec![42u8; 20 * 1024 * 1024];
    fs::write(&input, &bytes).unwrap();
    owner.add_files(&index.id, &[input], &Default::default()).unwrap();
    let hit = owner.file(&index.id, 1).unwrap();
    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(base.path().join("reader")).unwrap();
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    let cancel = DownloadCancel::new();
    let first = cancel.child_token();
    let out = base.path().join("out");
    let mut attempts = 0;
    let mut resumed = None;
    let mut map_id = None;
    let mut saw_active = false;
    let paths = reader
        .download_scheduled(
            &hit,
            &[],
            Some(&out),
            &cancel,
            |_, pending| {
                assert_eq!(pending.len(), 1);
                attempts += 1;
                if attempts == 1 {
                    return Ok(Turn::new(0, first.clone()));
                }
                assert!(reader.history().unwrap().is_empty());
                assert!(!out.join("sample.bin").exists());
                Ok(Turn::new(0, cancel.child_token()))
            },
            |p| {
                let map = p.blocks.unwrap();
                assert_eq!(*map_id.get_or_insert(map.id()), map.id());
                saw_active |= map.counts().downloading > 0;
                if first.is_cancelled() && p.done < p.total * 3 / 4 {
                    resumed.get_or_insert(p.done);
                }
                if p.done >= p.total * 3 / 4 {
                    first.cancel();
                }
            },
            |_, _| {},
        )
        .unwrap();
    assert!(saw_active);
    assert_eq!(attempts, 2);
    assert!(resumed.is_some_and(|n| n > 0));
    assert_eq!(fs::read(&paths[0]).unwrap(), bytes);
    let history = reader.history().unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].error.is_none());
}

#[test]
fn old_native_partials_resume_on_the_download_drive_and_publications_use_it_too() {
    let temp = tempdir().unwrap();
    let base = temp.path();
    let profile = base.join("reader");
    let out = base.join("out");
    let owner = Nova::open(base.join("owner")).unwrap();
    owner.set_downloads_dir(Some(&out)).unwrap();
    let index = owner.create_index("Files").unwrap();
    let input = base.join("original");
    let data = vec![17; 1_100_000];
    fs::write(&input, &data).unwrap();
    owner.add_files(&index.id, &[input], &Default::default()).unwrap();
    let hit = owner.file(&index.id, 1).unwrap();
    let root = hit.file.root.as_ref().unwrap();
    assert!(!owner.directory().join("files").join(root).exists());
    assert!(fs::read_dir(out.join(".nova-published"))
        .unwrap()
        .flatten()
        .any(|e| e.metadata().unwrap().len() == hit.file.size));
    let reader = Nova::open(&profile).unwrap();
    let legacy = profile.join("files").join(format!("{root}.download"));
    fs::write(&legacy, &data).unwrap();
    let paths = reader.download(&hit, &[], Some(&out), |p| assert_eq!(p.done, p.total)).unwrap();
    assert_eq!(fs::read(&paths[0]).unwrap(), data);
    assert!(!legacy.exists());
    assert!(!profile.join("files").join(root).exists());
}
