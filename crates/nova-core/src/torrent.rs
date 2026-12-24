pub(crate) mod pieces;
pub(crate) mod swarm;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerOptions, Session, SessionOptions,
};
use serde_bytes::ByteBuf;
use serde_json::{Map, Value};

use crate::bencode;
use crate::entry::{Source, TorrentSource};
use crate::files::{FileStore, RangeSource};
use crate::folder::FolderFile;
use crate::index::NewFile;
use crate::throttle::Limits;

pub const TORRENTS_DIR: &str = "torrents";
pub(crate) const MAX_INFO_SIZE: u64 = 64 * 1024 * 1024;
const BLOCKED: &str = "\
nova:0.0.0.0-0.255.255.255
nova:127.0.0.0-127.255.255.255
nova:169.254.0.0-169.254.255.255
nova:224.0.0.0-255.255.255.255
nova:::-::1
nova:::ffff:127.0.0.0-::ffff:127.255.255.255
nova:::ffff:169.254.0.0-::ffff:169.254.255.255
nova:fe80::-febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff
nova:ff00::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff
";
const POLL: Duration = Duration::from_millis(400);

/// Read a torrent as one entry. Files are listed when it holds a folder.
pub fn import(
    store: &FileStore,
    bytes: &[u8],
    fields: &Map<String, Value>,
) -> Result<(NewFile, Vec<FolderFile>), String> {
    if bytes.len() as u64 > MAX_INFO_SIZE {
        return Err("Torrent metadata exceeds 64 MiB".into());
    }
    let torrent = bencode::parse_torrent(bytes)?;
    let v2 = matches!(torrent.pieces, bencode::PieceHashes::Merkle(_));
    if torrent.name.len() > 4096 {
        return Err("The torrent name is too long".into());
    }
    if torrent.info.len() as u64 > MAX_INFO_SIZE || torrent.piece_length > crate::protocol::MAX_BLOCK {
        return Err("Torrent dictionary and pieces are each limited to 64 MiB".into());
    }
    let mut files: Vec<_> = torrent
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.padding)
        .map(|(i, f)| FolderFile {
            file: Some(i as u64),
            path: f.path.split('/').filter(|part| !matches!(*part, "" | ".")).collect::<Vec<_>>().join("/"),
            root: None,
            size: f.length,
            plain: None,
        })
        .collect();
    let size = files.iter().try_fold(0u64, |n, f| n.checked_add(f.size)).ok_or("Torrent length overflow")?;
    let file = if torrent.folder {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        None
    } else {
        files.clear();
        Some(0)
    };
    let (info_root, info_size) = store.import_bytes(&torrent.info).map_err(|e| e.to_string())?;
    let mut all = Map::new();
    all.insert("infohash".into(), hex::encode(&torrent.infohash).into());
    all.insert("piece_length".into(), torrent.piece_length.into());
    all.extend(fields.clone());
    let source = TorrentSource {
        file,
        infohash: ByteBuf::from(torrent.infohash),
        trackers: torrent.trackers,
        info_root: ByteBuf::from(info_root.to_vec()),
        info_size,
    };
    let source = if v2 { Source::TorrentV2(source) } else { Source::Torrent(source) };
    let entry = NewFile { root: None, source: Some(source), ..NewFile::native(&torrent.name, [0; 32], size, all) };
    Ok((entry, files))
}

pub fn fetch_layout(
    source: &mut dyn RangeSource,
    files: &FileStore,
    t: &TorrentSource,
) -> Result<(pieces::Layout, Vec<u8>), String> {
    let root: [u8; 32] = t.info_root.as_slice().try_into().map_err(|_| "bad info root")?;
    let info =
        files.fetch_to_vec(source, &root, t.info_size, MAX_INFO_SIZE).map_err(|e| format!("torrent info: {e}"))?;
    Ok((pieces::Layout::parse(&info, t)?, info))
}

pub struct Bridge {
    dir: PathBuf,
    session: Arc<tokio::sync::Mutex<Option<Arc<Session>>>>,
    opts: BridgeOptions,
    settings: Option<PathBuf>,
}

#[derive(Default, Clone)]
pub struct BridgeOptions {
    pub initial_peers: Vec<std::net::SocketAddr>,
    pub listen: bool,
    pub disable_dht: bool,
}

impl Bridge {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            settings: Some(data_dir.into()),
            ..Self::with_options(data_dir, BridgeOptions { listen: true, ..Default::default() })
        }
    }

    pub fn with_options(data_dir: &Path, opts: BridgeOptions) -> Self {
        Self { dir: data_dir.join(TORRENTS_DIR), session: Default::default(), opts, settings: None }
    }

    async fn session(&self) -> Result<Arc<Session>, String> {
        let mut slot = self.session.lock().await;
        // Check under the shutdown lock to avoid restarting a disabled bridge.
        if self.settings.as_ref().is_some_and(|dir| !crate::extensions::is_enabled(dir, crate::BITTORRENT)) {
            return Err("BitTorrent has been turned off.".into());
        }
        if let Some(session) = slot.as_ref() {
            return Ok(Arc::clone(session));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let blocklist_url = if self.settings.is_some() {
            let path = std::path::absolute(self.dir.join("blocked.p2p")).map_err(|e| e.to_string())?;
            std::fs::write(&path, BLOCKED).map_err(|e| e.to_string())?;
            Some(url::Url::from_file_path(&path).map_err(|_| "Invalid torrents folder")?.to_string())
        } else {
            None
        };
        let limits = self.settings.as_ref().map(|dir| Limits::of(dir));
        let options = SessionOptions {
            blocklist_url,
            dht: if self.opts.disable_dht {
                None
            } else {
                Some(DhtSessionConfig { persistence: None, ..Default::default() })
            },
            persistence: None,
            listen: if self.opts.listen {
                Some(ListenerOptions {
                    listen_addr: (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
                    ipv4_only: true,
                    ..Default::default()
                })
            } else {
                None
            },
            ratelimits: librqbit::limits::LimitsConfig {
                upload_bps: limits.as_ref().and_then(|l| l.up().outside()),
                download_bps: limits.as_ref().and_then(|l| l.down().outside()),
            },
            ..Default::default()
        };
        let session = Session::new_with_opts(self.dir.clone(), options)
            .await
            .map_err(|e| format!("starting the BitTorrent client: {e:#}"))?;
        *slot = Some(Arc::clone(&session));
        if let Some(dir) = self.settings.clone() {
            // Another process may disable the bridge or change the limits during a download.
            let sessions = Arc::downgrade(&self.session);
            let active = Arc::downgrade(&session);
            tokio::spawn(async move {
                let limits = Limits::of(&dir);
                let mut moved = (0, 0);
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let (Some(sessions), Some(active)) = (sessions.upgrade(), active.upgrade()) else {
                        break;
                    };
                    let mut slot = sessions.lock().await;
                    if !slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, &active)) {
                        break;
                    }
                    if !crate::extensions::is_enabled(&dir, crate::BITTORRENT) {
                        slot.take();
                        active.stop().await;
                        break;
                    }
                    let counters = active.stats_snapshot().counters;
                    let now = (counters.fetched_bytes, counters.uploaded_bytes);
                    let (down, up) = (limits.down(), limits.up());
                    down.note(now.0.saturating_sub(moved.0) as usize);
                    up.note(now.1.saturating_sub(moved.1) as usize);
                    // Setting a limit also refills it.
                    let (down, up) = (down.outside(), up.outside());
                    if active.ratelimits.get_download_bps() != down {
                        active.ratelimits.set_download_bps(down);
                    }
                    if active.ratelimits.get_upload_bps() != up {
                        active.ratelimits.set_upload_bps(up);
                    }
                    moved = now;
                }
            });
        }
        Ok(session)
    }

    #[cfg(test)]
    pub async fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.session.lock().await.as_ref().and_then(|s| s.listen_addr())
    }

    pub async fn stop(&self) {
        if let Some(session) = self.session.lock().await.take() {
            session.stop().await;
        }
    }

    pub async fn download(
        &self,
        info: &[u8],
        t: &TorrentSource,
        size: u64,
        seed: bool,
        cancel: &crate::DownloadCancel,
        progress: &mut (dyn FnMut(u64, Option<crate::BlockMap>) + Send),
    ) -> Result<PathBuf, String> {
        let session = self.session().await?;
        let bytes = bencode::torrent_file(info, &swarm::public_trackers(&t.trackers).await)?;
        let file = t.file()? as usize;
        let output = self.dir.join(hex::encode(&t.infohash));
        let opts = AddTorrentOptions {
            only_files: Some(vec![file]),
            overwrite: true,
            output_folder: Some(output.to_string_lossy().into_owned()),
            initial_peers: if self.opts.initial_peers.is_empty() {
                None
            } else {
                Some(self.opts.initial_peers.clone())
            },
            ..Default::default()
        };
        let (id, handle) =
            match session.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await.map_err(|e| format!("{e:#}"))? {
                AddTorrentResponse::Added(id, handle) | AddTorrentResponse::AlreadyManaged(id, handle) => (id, handle),
                AddTorrentResponse::ListOnly(_) => return Err("unexpected list-only response".into()),
            };
        let receive = async {
            handle.wait_until_initialized().await.map_err(|e| format!("{e:#}"))?;
            let (relative, len, pieces, unit) = handle
                .with_metadata(|m| {
                    m.file_infos.get(file).map(|f| {
                        (f.relative_filename.clone(), f.len, f.piece_range_usize(), m.lengths().default_piece_length())
                    })
                })
                .map_err(|e| format!("{e:#}"))?
                .ok_or_else(|| format!("the torrent has no file {file}"))?;
            if len != size {
                return Err(format!("the torrent says this file is {len} bytes, the index says {size}"));
            }
            if let Some(selected) = handle.only_files() {
                if !selected.contains(&file) {
                    let union = selected.into_iter().chain([file]).collect();
                    session.update_only_files(&handle, &union).await.map_err(|e| format!("{e:#}"))?;
                }
            }
            let api = librqbit::Api::new(session.clone(), None);
            loop {
                if !self.session.lock().await.as_ref().is_some_and(|s| Arc::ptr_eq(s, &session)) {
                    return Err("BitTorrent has been turned off.".into());
                }
                let stats = handle.stats();
                if let Some(err) = stats.error {
                    return Err(format!("torrent download failed: {err}"));
                }
                let done = stats.file_progress.get(file).copied().unwrap_or(0).min(size);
                let map = api.api_dump_haves(TorrentIdOrHash::Id(id)).ok().and_then(|(bits, _)| {
                    let have = bits.get(pieces.clone())?;
                    Some(crate::BlockMap::torrent(size, unit.into(), have.len() as u64, |range| {
                        have[range].count_ones() as u32
                    }))
                });
                progress(done, map);
                if stats.finished {
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
            Ok(handle.output_folder().join(relative))
        };
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(crate::DOWNLOAD_CANCELLED.into()),
            result = receive => result,
        };
        if !seed || result.is_err() {
            // Other files may still use this torrent.
            let others: std::collections::HashSet<_> =
                handle.only_files().unwrap_or_default().into_iter().filter(|&i| i != file).collect();
            if others.is_empty() {
                let _ = session.delete(TorrentIdOrHash::Id(id), false).await;
            } else {
                let _ = session.update_only_files(&handle, &others).await;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::tests::sample_torrent;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nova-torrent-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn import_records_one_folder_with_the_info_stored() {
        let dir = temp_dir("import");
        let store = FileStore::open(&dir.join("files")).unwrap();
        let custom = Map::from_iter([("year".to_string(), 2024.into()), ("piece_length".to_string(), "mine".into())]);
        let (entry, files) = import(&store, &sample_torrent(), &custom).unwrap();
        assert_eq!((entry.name.as_str(), entry.size, entry.root), ("sample", 150, None));
        assert_eq!((&entry.fields["year"], &entry.fields["piece_length"]), (&2024.into(), &"mine".into()));
        let rows: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.file, f.size)).collect();
        // Indices are the torrent's own. Padding counts but is not listed.
        assert_eq!(rows, [("b.bin", Some(2), 50), ("dir/a.txt", Some(0), 100)]);
        let Some(Source::Torrent(t)) = &entry.source else { panic!("torrent source") };
        assert_eq!((t.file, t.trackers.len()), (None, 2));
        assert_eq!(hex::encode(&t.infohash), entry.fields["infohash"]);

        let single =
            b"d8:announce3:x:y4:infod6:lengthi7e4:name5:one.b12:piece lengthi16e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";
        let (one, list) = import(&store, single, &Map::new()).unwrap();
        assert!(list.is_empty() && !one.source.as_ref().unwrap().is_folder());
        assert_eq!((one.name.as_str(), one.size), ("one.b", 7));

        let mut source = store.clone();
        let client = FileStore::open(&dir.join("client-files")).unwrap();
        let (_, info) = fetch_layout(&mut source, &client, t).unwrap();
        assert_eq!(bencode::infohash(&info).as_slice(), t.infohash.as_slice());
        let mut wrong = t.clone();
        wrong.infohash = ByteBuf::from(vec![0u8; 20]);
        assert!(fetch_layout(&mut source, &client, &wrong).err().unwrap().contains("does not match"));
        let mut huge = t.clone();
        huge.info_size = MAX_INFO_SIZE + 1;
        assert!(fetch_layout(&mut source, &client, &huge).is_err());
        assert!(import(&store, b"not a torrent", &Map::new()).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_external_settings_change_stops_an_active_session() {
        let root = tempfile::tempdir().unwrap();
        let node = crate::Nova::open(root.path()).unwrap();
        let mut bridge = Bridge::new(root.path());
        bridge.opts.disable_dht = true;
        assert!(bridge.session().await.is_err());
        node.set_extension(crate::BITTORRENT, true).unwrap();
        bridge.session().await.unwrap();
        assert!(bridge.listen_addr().await.is_some());
        let blocked = bridge.session().await.unwrap().blocklist.len();
        assert_eq!(blocked, BLOCKED.lines().count(), "every range must parse");
        node.set_extension(crate::BITTORRENT, false).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while bridge.listen_addr().await.is_some() {
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn downloads_a_file_from_a_seeding_peer() {
        let seed_dir = temp_dir("seed");
        let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let shared = seed_dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("big.bin"), &content).unwrap();
        fs::write(shared.join("small.txt"), b"hello torrent").unwrap();

        let seeder =
            Bridge::with_options(&seed_dir, BridgeOptions { listen: true, disable_dht: true, ..Default::default() });
        let seed_session = seeder.session().await.unwrap();
        let (created, _handle) = seed_session
            .create_and_serve_torrent(
                &shared,
                librqbit::CreateTorrentOptions { name: Some("shared"), trackers: vec![], piece_length: Some(16384) },
            )
            .await
            .unwrap();
        let torrent_bytes = created.as_bytes().unwrap();
        let seed_addr = seed_session.listen_addr().expect("seeder listens");
        let peer = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, seed_addr.port()));

        let pub_dir = temp_dir("publisher");
        let store = FileStore::open(&pub_dir.join("files")).unwrap();
        let (entry, files) = import(&store, &torrent_bytes, &Map::new()).unwrap();
        let big = files.iter().find(|f| f.path == "big.bin").unwrap();
        let Some(Source::Torrent(t)) = entry.source else { panic!() };
        let t = &TorrentSource { file: big.file, ..t };

        let client_dir = temp_dir("client");
        let mut source = store.clone();
        let (_, info) = fetch_layout(&mut source, &FileStore::open(&client_dir.join("files")).unwrap(), t).unwrap();
        let waiting =
            Bridge::with_options(&temp_dir("waiting"), BridgeOptions { disable_dht: true, ..Default::default() });
        let cancel = crate::DownloadCancel::new();
        let stopped = tokio::time::timeout(
            Duration::from_secs(10),
            waiting.download(&info, t, big.size, true, &cancel, &mut |_, _| cancel.cancel()),
        )
        .await
        .unwrap();
        assert_eq!(stopped.unwrap_err(), crate::DOWNLOAD_CANCELLED);
        assert_eq!(waiting.session().await.unwrap().with_torrents(|torrents| torrents.count()), 0);
        waiting.stop().await;
        let bridge = Bridge::with_options(
            &client_dir,
            BridgeOptions { initial_peers: vec![peer], listen: false, disable_dht: true },
        );
        let mut last = 0;
        let path = bridge
            .download(&info, t, big.size, false, &crate::DownloadCancel::new(), &mut |n, blocks| {
                last = n;
                if n == big.size {
                    let b = blocks.unwrap();
                    assert_eq!(b.counts().downloaded, b.total());
                    assert_eq!(b.block_bytes(), 16384);
                }
            })
            .await
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), content);
        assert_eq!(last, content.len() as u64);
        assert!(path.starts_with(client_dir.join(TORRENTS_DIR)));

        let err = bridge
            .download(&info, t, big.size + 1, false, &crate::DownloadCancel::new(), &mut |_, _| {})
            .await
            .unwrap_err();
        assert!(err.contains("bytes"), "{err}");

        bridge.stop().await;
        assert!(bridge.listen_addr().await.is_none());
        seeder.stop().await;
    }
}

#[cfg(test)]
mod preservation_tests {
    use super::*;
    use crate::{protocol, replication::Policy, Nova, BITTORRENT};
    use std::{
        fs,
        net::{Ipv4Addr, SocketAddr},
    };
    fn local(port: u16) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, port).into()
    }

    #[test]
    fn bounded_swarm_bootstrap_then_nova_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let seed = Bridge::with_options(
            &root.join("seed"),
            BridgeOptions { listen: true, disable_dht: true, ..Default::default() },
        );
        let dir = root.join("contents");
        fs::create_dir(&dir).unwrap();
        let content = (0..270123u32).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        fs::write(dir.join("main.bin"), &content).unwrap();
        fs::write(dir.join("edge.txt"), b"shared edge").unwrap();
        let session = rt.block_on(seed.session()).unwrap();
        let (torrent, _handle) = rt
            .block_on(session.create_and_serve_torrent(
                &dir,
                librqbit::CreateTorrentOptions { name: Some("test"), trackers: vec![], piece_length: Some(65536) },
            ))
            .unwrap();
        let path = root.join("demo.torrent");
        fs::write(&path, torrent.as_bytes().unwrap()).unwrap();
        let publisher = Nova::open(root.join("publisher")).unwrap();
        publisher.generate_key("A", None).unwrap();
        publisher.set_extension(BITTORRENT, true).unwrap();
        let id = publisher.create_index("Catalog").unwrap().id;
        publisher.import_torrents(&id, &[path], &Map::new()).unwrap();
        let v = publisher.publish(&id, "A", None).unwrap();
        let server = publisher.serve_direct().unwrap();
        let mut walker = publisher.fetcher();
        let (directory, _) = protocol::catalog(&publisher.files, &v.id).unwrap();
        assert_eq!(directory.external_only, 0);
        assert_eq!(directory.bridged, 1);
        let mut parts = [vec![], vec![]];
        let mut payload = vec![];
        let mut middle = String::new();
        for i in 0..16 {
            let Ok(items) = crate::distributed::locate(&mut walker, directory.content.clone(), &format!("{i:x}"), true)
            else {
                continue;
            };
            for item in items {
                let k = item.key().unwrap();
                if matches!(item, protocol::Item::Block { .. }) {
                    if matches!(item, protocol::Item::Block { ordinal: 2, .. }) {
                        middle = k.clone();
                    }
                    payload.push(k.clone());
                }
                let group = match item {
                    protocol::Item::Block { ordinal, .. } => ordinal % 2,
                    _ => 1,
                };
                parts[group as usize].push(k[..16].to_owned());
            }
        }
        assert_eq!(payload.len(), 5);
        let mut servers = vec![];
        let mut peers = vec![];
        swarm::TEST_PEER.set(Some(local(session.listen_addr().unwrap().port())));
        for (i, prefixes) in parts.into_iter().enumerate() {
            let path = root.join(format!("volunteer{i}"));
            let mut n = Nova::open(&path).unwrap();
            n.set_peers(vec![local(server.port)]);
            n.fetch_light(&v.id, Some(&v.signer)).unwrap();
            let policy = Policy { budget: Some(260000), metadata: false, prefixes, ..Default::default() };
            let off = n.replicate(&v.index_id, policy.clone()).unwrap();
            assert!(off.failed > 0);
            n.set_extension(BITTORRENT, true).unwrap();
            let status = n.replicate(&v.index_id, policy.clone()).unwrap();
            assert_eq!(status.failed, 0, "{status:?}");
            assert!(!status.limited, "{status:?}");
            assert!(status.used < content.len() as u64);
            assert_eq!(status.chunks_held, policy.prefixes.len() as u64);
            assert!(!path.join(TORRENTS_DIR).exists());
            assert!(!path.join("fetched").exists());
            n.set_extension(BITTORRENT, false).unwrap();
            let s = n.serve_direct().unwrap();
            peers.push(local(s.port));
            servers.push(s);
        }
        swarm::TEST_PEER.set(None);
        rt.block_on(seed.stop());
        let mut meta = Nova::open(root.join("meta")).unwrap();
        meta.set_peers(vec![local(server.port)]);
        meta.fetch_light(&v.id, Some(&v.signer)).unwrap();
        let status = meta.replicate(&v.index_id, Policy { content: false, ..Default::default() }).unwrap();
        assert_eq!(status.metadata_held, 1);
        let s = meta.serve_direct().unwrap();
        peers.push(local(s.port));
        servers.push(s);
        let mut fields = publisher.file(&id, 1).unwrap().file.fields;
        fields.insert("rating".into(), 42.into());
        fields.insert("piece_length".into(), 1.into()); // untrusted, editable
        publisher.set_fields(&id, 1, fields).unwrap();
        let next = publisher.publish(&id, "A", None).unwrap();
        assert_eq!(protocol::catalog(&publisher.files, &next.id).unwrap().0.content, directory.content);
        drop(server);
        drop(publisher);
        let mut reader = Nova::open(root.join("reader")).unwrap();
        reader.set_peers(peers.clone());
        let status = reader.fetch_light(&v.id, Some(&v.signer)).unwrap();
        assert!(matches!(status, crate::FetchOutcome::Done { .. }));
        let mirror = reader.replicate(&v.index_id, Policy { budget: None, ..Default::default() }).unwrap();
        assert_eq!(mirror.failed, 0, "{mirror:?}");
        assert_eq!(mirror.chunks_held, 8);
        let tampered = root.join("volunteer0").join("replicas").join(&v.index_id).join(format!("p{middle}"));
        let original = fs::read(&tampered).unwrap();
        fs::write(&tampered, vec![0u8; original.len()]).unwrap();
        let restart = root.join("restart");
        let mut interrupted = Nova::open(&restart).unwrap();
        interrupted.set_peers(peers.clone());
        interrupted.fetch_light(&v.id, Some(&v.signer)).unwrap();
        let chosen = interrupted.file(&v.index_id, 1).unwrap();
        let main = ["main.bin".to_string()];
        let dest = root.join("resume");
        let err = interrupted.download(&chosen, &main, Some(&dest), |_| {}).unwrap_err();
        assert!(err.contains("piece 2"), "{err}");
        assert!(!dest.join("test/main.bin").exists());
        drop(interrupted);
        let mirror_server = reader.serve_direct().unwrap();
        let mut resumed = Nova::open(&restart).unwrap();
        peers.push(local(mirror_server.port));
        resumed.set_peers(peers);
        let saved = resumed.download(&chosen, &main, Some(&dest), |_| {}).unwrap();
        assert_eq!(saved, [dest.join("test").join("main.bin")]);
        assert_eq!(fs::read(&saved[0]).unwrap(), content);
        drop(servers);
        drop(mirror_server);
        reader.set_peers(vec![]);
        reader.fetch(&v.id, Some(&v.signer), |_, _| {}).unwrap();
        let hit = reader.file(&v.index_id, 1).unwrap();
        let cancel = crate::DownloadCancel::new();
        let mut completed = vec![];
        let result = reader.download_cancellable(
            &hit,
            &[],
            Some(&root.join("cancelled")),
            &cancel,
            |p| assert_eq!(p.position, 1),
            |_, path| {
                completed.push(path.to_owned());
                cancel.cancel();
            },
        );
        assert_eq!(result.unwrap_err(), crate::DOWNLOAD_CANCELLED);
        assert_eq!(completed.len(), 1);
        assert!(completed[0].is_file());
        let files = reader.folder_files(&hit).unwrap();
        let members: Vec<_> =
            files.iter().map(|f| crate::Hit { file: hit.file.member(f), ..hit.clone() }).chain([hit.clone()]).collect();
        // Files come in path order. An unfinished folder is not marked saved.
        assert_eq!(reader.download_paths(&members).unwrap(), [Some(completed[0].clone()), None, None]);
        let rest = reader.download(&hit, &[], Some(&root.join("cancelled")), |p| assert_eq!(p.position, 2)).unwrap();
        assert_eq!(rest[0], completed[0]);
        assert_eq!(reader.download_paths(&members).unwrap()[2], Some(root.join("cancelled/test")));
        let paths = reader.download(&hit, &[], Some(&root.join("out")), |_| {}).unwrap();
        assert_eq!(paths.len(), 2);
        for p in paths {
            assert_eq!(fs::read(&p).unwrap(), fs::read(dir.join(p.file_name().unwrap())).unwrap());
        }
        assert!(!reader.directory().join(TORRENTS_DIR).exists());
        reader.remove_replication(&v.index_id).unwrap();
        let pins = reader.serve_direct().unwrap();
        let mut copy = Nova::open(root.join("copy")).unwrap();
        copy.set_peers(vec![local(pins.port)]);
        let copied = copy.download(&chosen, &main, Some(&root.join("from-pins")), |_| {}).unwrap();
        assert_eq!(fs::read(&copied[0]).unwrap(), content);
    }
}

#[cfg(test)]
mod v2_tests;
