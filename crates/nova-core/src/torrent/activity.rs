//! Local BitTorrent counters. The seeding lock gives a single writer for elapsed time and seed uploads.
//! Keep frequent updates separate from the seed ledger, whose modification time triggers a full reload.
use crate::TorrentSettings;
use crate::{
    entry::{Source, TorrentSource},
    extensions,
    protocol::err,
    Hit, Nova, BITTORRENT,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::Instant,
};

pub(super) fn settings(base: &Path) -> Result<TorrentSettings, String> {
    let mut settings = extensions::load(base)?.torrent;
    settings.load_filter(false)?;
    settings.validate()?;
    Ok(settings)
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Live {
    pub proxy_error: bool,
    pub discovery: Option<super::discovery::Sources>,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub rates: std::collections::HashMap<String, (u64, u64)>,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub clients: std::collections::HashMap<String, String>,
    pub peers: Vec<String>,
    pub uploaded: u64,
    pub eta: Option<u64>,
}

/// Shared with the I/O task while a peer is busy sending or receiving blocks.
pub(super) struct ConnectionStats {
    pub addr: std::net::SocketAddr,
    pub client: OnceLock<String>,
    pub bytes: crate::traffic::Meter,
}

impl ConnectionStats {
    pub fn new(addr: std::net::SocketAddr) -> Arc<Self> {
        Arc::new(Self { addr, client: OnceLock::new(), bytes: Default::default() })
    }
}

// Fallback for connections without an extended client handshake.
fn peer_client(id: &[u8; 20]) -> Option<&'static str> {
    if id[0] != b'-' || id[7] != b'-' {
        return None;
    }
    Some(match &id[1..3] {
        b"NV" => "Nova",
        b"qB" => "qBittorrent",
        b"TR" => "Transmission",
        b"UT" => "µTorrent",
        b"DE" => "Deluge",
        b"LT" => "libtorrent",
        b"AZ" => "Vuze",
        b"BT" => "BitTorrent",
        b"WW" => "WebTorrent",
        _ => return None,
    })
}

impl Live {
    pub fn connections(peers: &std::collections::HashMap<[u8; 20], Arc<ConnectionStats>>, seeding: bool) -> Self {
        let mut live = Self::default();
        let now = Instant::now();
        for (id, peer) in peers {
            let addr = peer.addr.to_string();
            if let Some(name) = peer.client.get().map(String::as_str).or_else(|| peer_client(id)) {
                live.clients.insert(addr.clone(), name.to_owned());
            }
            let rate = peer.bytes.rate_at(now);
            let rates = live.rates.entry(addr).or_default();
            if seeding {
                rates.1 += rate;
            } else {
                rates.0 += rate;
            }
        }
        live.peers = live.rates.keys().cloned().collect();
        live.peers.sort();
        live
    }
}

#[derive(Debug, Serialize)]
pub struct TorrentStatus {
    pub state: &'static str,
    pub discovery: Option<super::discovery::Sources>,
    pub peers: Vec<String>,
    /// Tracker origins only. Never expose personal paths, queries or login details.
    pub trackers: Vec<String>,
    pub uploaded: u64,
    pub ratio: f64,
    pub seeded_seconds: u64,
    pub inactive_seconds: u64,
    pub time_left_seconds: Option<u64>,
    pub limit_reached: bool,
}

const DB: &str = "torrent-activity.sqlite";

pub(super) fn open(base: &Path) -> Result<Connection, String> {
    let path = base.join(DB);
    #[cfg(unix)]
    if !path.exists() {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::File::options().create(true).append(true).mode(0o600).open(&path).map_err(err)?;
    }
    let db = crate::database::open(&path)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS activity(
        hash BLOB PRIMARY KEY, uploaded INTEGER DEFAULT 0, millis INTEGER DEFAULT 0,idle INTEGER DEFAULT 0,
        seed TEXT, seed_at INTEGER, download TEXT, download_at INTEGER) WITHOUT ROWID;",
    )
    .map_err(err)?;
    if db.prepare("SELECT idle FROM activity").is_err() {
        if let Err(e) = db.execute_batch("ALTER TABLE activity ADD COLUMN idle INTEGER DEFAULT 0") {
            db.prepare("SELECT idle FROM activity").map_err(|_| err(e))?;
        }
    }
    Ok(db)
}

pub(super) fn start(db: &Connection, hash: &[u8]) -> Result<(u64, u64, u64), String> {
    // Late reports from a seeder that has just been removed must not recreate its counters.
    db.execute("INSERT OR IGNORE INTO activity(hash) VALUES (?)", [hash]).map_err(err)?;
    Ok(db
        .query_row("SELECT uploaded,millis,idle FROM activity WHERE hash=?", [hash], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64))
        })
        .optional()
        .map_err(err)?
        .unwrap_or_default())
}

pub(super) fn seed(db: &Connection, hash: &[u8], uploaded: u64, millis: u64, live: Option<Live>) -> Result<(), String> {
    let live = live.map(|v| serde_json::to_string(&v)).transpose().map_err(err)?;
    db.execute(
        "UPDATE activity SET idle=CASE WHEN ?1>0 THEN 0 ELSE idle+?2 END,uploaded=uploaded+?1,millis=millis+?2,seed=?,seed_at=unixepoch() WHERE hash=?",
        params![uploaded as i64, millis as i64, live, hash],
    )
    .map_err(err)?;
    Ok(())
}

pub(super) fn download(base: &Path, hash: &[u8], live: Option<Live>, finished_upload: u64) {
    let write = || -> Result<(), String> {
        let live = live.map(|v| serde_json::to_string(&v)).transpose().map_err(err)?;
        open(base)?
            .execute(
                "INSERT INTO activity(hash,download,download_at,uploaded) VALUES (?,?,unixepoch(),?)
            ON CONFLICT(hash) DO UPDATE SET download=excluded.download,download_at=excluded.download_at,
            uploaded=uploaded+excluded.uploaded",
                params![hash, live, finished_upload as i64],
            )
            .map_err(err)?;
        Ok(())
    };
    if let Err(e) = write() {
        eprintln!("Torrent activity: {e}")
    }
}

/// The CLI, seeder and desktop can be in different processes. Use the same
/// freshness window as Details and collapse endpoints shared by several torrents.
pub(crate) fn connected(base: &Path, hash: Option<&[u8]>) -> Result<Vec<crate::Peer>, String> {
    if !base.join(DB).is_file() || !extensions::is_enabled(base, BITTORRENT) {
        return Ok(vec![]);
    }
    let db = Connection::open_with_flags(
        base.join(DB),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(err)?;
    let mut read = db
        .prepare(
            "SELECT download FROM activity WHERE (?1 IS NULL OR hash=?1) AND download_at>=unixepoch()-4 AND download IS NOT NULL
        UNION ALL SELECT seed FROM activity WHERE (?1 IS NULL OR hash=?1) AND seed_at>=unixepoch()-4 AND seed IS NOT NULL",
        )
        .map_err(err)?;
    let mut all = std::collections::BTreeMap::new();
    for raw in read.query_map([hash], |r| r.get::<_, String>(0)).map_err(err)? {
        let Ok(live) = serde_json::from_str::<Live>(&raw.map_err(err)?) else { continue };
        for address in live.peers {
            let Ok(socket) = address.parse::<std::net::SocketAddr>() else { continue };
            let row = all.entry(socket).or_insert_with(|| crate::Peer::from_bridge(BITTORRENT, address.clone()));
            if let Some(client) = live.clients.get(&address) {
                row.client.clone_from(client);
            }
            if let Some(&(down, up)) = live.rates.get(&address) {
                row.download_rate = row.download_rate.saturating_add(down);
                row.upload_rate = row.upload_rate.saturating_add(up);
            }
        }
    }
    Ok(all.into_values().collect())
}

pub(super) fn forget(base: &Path, hash: &[u8]) -> Result<(), String> {
    if base.join(DB).is_file() {
        open(base)?.execute("DELETE FROM activity WHERE hash=?", [hash]).map_err(err)?;
    }
    Ok(())
}

fn origin(text: &str) -> Option<String> {
    let url = url::Url::parse(text).ok()?;
    let host = url.host()?;
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let name = if super::ledger::is_personal(&format!("{}://{host}{port}", url.scheme())) {
        "Private tracker".into()
    } else {
        format!("{}://{host}{port}", url.scheme())
    };
    Some(name)
}

impl Nova {
    pub fn torrent_settings(&self) -> Result<TorrentSettings, String> {
        Ok(extensions::load(&self.profile)?.torrent)
    }

    pub fn set_connection_settings(&self, route: crate::ConnectionSettings) -> Result<(), String> {
        route.validate()?;
        {
            let _lock = crate::write_lock(&self.profile)?;
            let mut current = extensions::load(&self.profile)?;
            if current.connection == route {
                return Ok(());
            }
            current.torrent.connection = route.clone();
            current.torrent.validate()?;
            current.proxy_password = route.proxy_password.clone();
            current.connection = route.clone();
            extensions::save(&self.profile, &current)?;
        }
        self.restart_transports(Some(route.restricted()));
        Ok(())
    }

    pub fn set_torrent_settings(&self, mut options: TorrentSettings) -> Result<(), String> {
        let mut current = self.torrent_settings()?;
        let limits = options.seeding_limits();
        if limits != current.seeding_limits() {
            limits.apply(&mut current);
            // A shared limit change should work even when a blocklist drive is offline.
            if current == options {
                return self.set_seeding_limits(limits);
            }
        }
        options.validate()?;
        options.load_filter(false)?;
        if options.tracker_list_url.is_empty() {
            options.tracker_list.clear();
        } else if current.tracker_list_url != options.tracker_list_url || options.tracker_list.is_empty() {
            if self.private_peers_only()? {
                return Err("Turn off Private peers only before fetching a new tracker list.".into());
            }
            options.refresh_tracker_list()?;
        }
        let reroute = {
            let _lock = crate::write_lock(&self.profile)?;
            let mut current = extensions::load(&self.profile)?;
            let changed = current.connection != options.connection;
            current.connection = options.connection.clone();
            current.proxy_password = options.connection.proxy_password.clone();
            current.torrent = options;
            extensions::save(&self.profile, &current)?;
            changed
        };
        self.restart_transports(if reroute { Some(self.connection_settings()?.restricted()) } else { None });
        Ok(())
    }
    fn restart_transports(&self, change: Option<bool>) {
        if let (Some(restricted), Some(network)) = (change, &self.network) {
            if restricted {
                network._server.slots.close();
            }
            network.discovery.route_changed(restricted);
        }
        self.stop_bridge();
        self.bridge.seeder.lock().unwrap().take();
    }

    pub fn torrent_status(&self, hit: &Hit) -> Result<Option<TorrentStatus>, String> {
        let Some(value) = &hit.file.source else { return Ok(None) };
        let source = Source::from_json(value)?;
        let Some(t) = source.torrent() else { return Ok(None) };
        let size = super::ledger::seed_size(&self.profile, &t.infohash)?;
        self.activity(t, size, hit.file.size).map(Some)
    }

    pub(super) fn activity(&self, t: &TorrentSource, held: u64, size: u64) -> Result<TorrentStatus, String> {
        let base = &self.profile;
        let options = settings(base)?;
        let hash = t.infohash.as_slice();
        let (up, millis, seed, download, idle) = if base.join(DB).is_file() {
            // Abrupt termination (including a CLI interrupted by Ctrl+C) must not leave peers looking connected.
            open(base)?
                .query_row(
                    "SELECT uploaded,millis,
                CASE WHEN seed_at >= unixepoch()-4 THEN seed END,
                CASE WHEN download_at >= unixepoch()-4 THEN download END,idle FROM activity WHERE hash=?",
                    [hash],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)? as u64,
                            r.get::<_, i64>(1)? as u64,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, i64>(4)? as u64,
                        ))
                    },
                )
                .optional()
                .map_err(err)?
                .unwrap_or_default()
        } else {
            Default::default()
        };
        let downloading = download.is_some();
        let seeding = seed.is_some();
        let live: Live =
            download.or(seed).map(|s| serde_json::from_str(&s)).transpose().map_err(err)?.unwrap_or_default();
        let uploaded = up.saturating_add(live.uploaded);
        let limit_reached = held > 0 && options.reached(held, uploaded, millis, idle);
        let mut known = super::ledger::with_trackers(base, t).trackers;
        if options.append_trackers || !options.tracker_list_url.is_empty() {
            let private = crate::protocol::hash(&t.info_root)
                .ok()
                .and_then(|h| self.public.get(&h).ok().flatten())
                .and_then(|info| super::pieces::Layout::parse(&info, t).ok())
                .is_none_or(|l| l.private);
            known = options.trackers_for(known, private);
        }
        let state = if !extensions::is_enabled(base, BITTORRENT) {
            "Disabled"
        } else if downloading {
            "Downloading"
        } else if held == 0 {
            "Idle"
        } else if limit_reached && options.seed_action == crate::SeedAction::SuperSeed {
            "Super seeding"
        } else if limit_reached {
            "Limit reached"
        } else if options.proxied() && !known.iter().any(|t| super::swarm::proxy_tracker(t).is_some()) {
            "Needs HTTP(S) tracker"
        } else if seeding && live.proxy_error && live.peers.is_empty() {
            "Tracker unavailable on selected route"
        } else if seeding {
            "Seeding"
        } else {
            "Waiting"
        };
        let denominator = if held > 0 { held } else { size };
        let ratio = uploaded as f64 / denominator.max(1) as f64;
        let trackers = known.iter().filter_map(|t| origin(t)).collect();
        let time_left_seconds = if downloading {
            live.eta
        } else if limit_reached {
            Some(0)
        } else if held > 0 {
            options.remaining(millis, idle)
        } else {
            None
        };
        Ok(TorrentStatus {
            state,
            discovery: live.discovery,
            peers: live.peers,
            trackers,
            uploaded,
            ratio,
            seeded_seconds: millis / 1000,
            inactive_seconds: idle / 1000,
            time_left_seconds,
            limit_reached,
        })
    }
}

#[test]
fn connection_reports_identify_clients_and_measure_each_direction() {
    let addr = "192.0.2.24:6881";
    let peer = ConnectionStats::new(addr.parse().unwrap());
    let peers = [(*b"-qB4500-012345678901", peer.clone())].into();
    peer.bytes.add(1024);
    let down = Live::connections(&peers, false);
    assert_eq!(down.clients[addr], "qBittorrent");
    assert_eq!(down.rates[addr], (1024, 0));
    peer.client.set(crate::traffic::client_name(" Test\0 client\r\n").unwrap()).unwrap();
    let up = Live::connections(&peers, true);
    assert_eq!(up.clients[addr], "Test client");
    assert_eq!(up.rates[addr], (0, 1024));
    assert!(peer_client(&[0; 20]).is_none());
    let old = serde_json::from_str::<Live>(r#"{"peers":["192.0.2.24:6881"]}"#).unwrap();
    assert!(old.clients.is_empty());
}

#[test]
fn peers_show_only_current_connections_and_combine_the_same_bridge_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let node = Nova::open(base).unwrap();
    node.set_extension(BITTORRENT, true).unwrap();
    let db = open(base).unwrap();
    let endpoint = "192.0.2.24:6881";
    let report = |down, up| Live {
        peers: vec![endpoint.to_owned()],
        rates: [(endpoint.to_owned(), (down, up))].into(),
        clients: [(endpoint.to_owned(), "Test client".into())].into(),
        ..Default::default()
    };
    download(base, &[1; 20], Some(report(512, 30)), 0);
    start(&db, &[2; 20]).unwrap();
    seed(&db, &[2; 20], 0, 0, Some(report(0, 50))).unwrap();
    let peers = node.peers();
    assert_eq!(peers.len(), 1);
    let p = &peers[0];
    assert_eq!(p.bridge, Some(BITTORRENT));
    assert_eq!(p.id, "BitTorrent");
    assert_eq!(p.client, "Test client");
    assert_eq!(p.addr, endpoint);
    assert_eq!((p.download_rate, p.upload_rate), (512, 80));
    let first = connected(base, Some(&[1; 20])).unwrap();
    assert_eq!((first[0].download_rate, first[0].upload_rate), (512, 30));
    let second = connected(base, Some(&[2; 20])).unwrap();
    assert_eq!((second[0].download_rate, second[0].upload_rate), (0, 50));
    assert!(connected(base, Some(&[3; 20])).unwrap().is_empty());
    let limits = crate::throttle::Limits::of(base);
    let mirror = limits.traffic.bridge("gnutella2", endpoint.to_owned(), None);
    mirror.received(512);
    assert_eq!(node.peers().len(), 2);
    download(base, &[1; 20], None, 0);
    db.execute("UPDATE activity SET seed_at=0", []).unwrap();
    let peers = node.peers();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].id, "Gnutella2");
    assert!(peers[0].download_rate > 0);
    drop(mirror);
    assert!(node.peers().is_empty());
}
