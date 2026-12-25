//! Torrents that are opened with Nova, from a file or a magnet link.
use super::{swarm, Bridge, MAX_INFO_SIZE};
use crate::access::Reader;
use crate::{bencode, extensions, index, DownloadCancel, Hit, Nova, BITTORRENT, DOWNLOAD_CANCELLED};
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// How long peers get to answer. A torrent without any would be looked for forever.
const SEARCH: Duration = Duration::from_secs(180);
const TRACKERS: usize = 64;

/// A link to a torrent, which peers have.
#[derive(Clone, Debug, PartialEq)]
pub struct Magnet {
    infohash: [u8; 20],
    /// What the link calls it. Anyone can write one, so the torrent can have another name.
    pub name: String,
    trackers: Vec<String>,
}

impl Magnet {
    pub fn parse(link: &str) -> Result<Self, String> {
        let link = url::Url::parse(link.trim()).ok().filter(|url| url.scheme() == "magnet");
        let link = link.ok_or("This is not a magnet link.")?;
        let (mut infohash, mut v2) = (None, false);
        let (mut name, mut trackers) = (String::new(), vec![]);
        for (key, value) in link.query_pairs() {
            // Several values of one kind can be numbered, as in `tr.1`.
            match key.split('.').next().unwrap_or_default() {
                "xt" => {
                    let lower = value.to_ascii_lowercase();
                    v2 |= lower.starts_with("urn:btmh:");
                    infohash = infohash.or(lower.strip_prefix("urn:btih:").and_then(infohash_of));
                }
                "dn" if name.is_empty() => {
                    name = value.chars().filter(|c| !c.is_control()).take(200).collect::<String>().trim().into();
                }
                "tr" if trackers.len() < TRACKERS && !value.is_empty() => trackers.push(value.into_owned()),
                _ => (),
            }
        }
        match infohash {
            Some(infohash) => Ok(Self { infohash, name, trackers }),
            None if v2 => Err("This magnet link is for a v2 torrent. Open its .torrent file instead.".into()),
            None => Err("This magnet link does not say which torrent it is for.".into()),
        }
    }
}

/// Reads the hash in hexadecimal or in base32, as older links have it.
fn infohash_of(text: &str) -> Option<[u8; 20]> {
    let bytes = match text.len() {
        40 => hex::decode(text).ok()?,
        32 => data_encoding::BASE32.decode(text.to_ascii_uppercase().as_bytes()).ok()?,
        _ => return None,
    };
    bytes.try_into().ok()
}

/// A torrent that can be added to an index.
#[derive(Clone, Debug)]
pub struct Torrent {
    pub name: String,
    pub size: u64,
    pub files: usize,
    infohash: Vec<u8>,
    bytes: Vec<u8>,
}

impl Torrent {
    fn read(bytes: Vec<u8>) -> Result<Self, String> {
        let torrent = bencode::parse_torrent(&bytes)?;
        let files = torrent.files.iter().filter(|f| !f.padding);
        let size = files.clone().try_fold(0u64, |n, f| n.checked_add(f.length)).ok_or("Torrent length overflow")?;
        Ok(Self { name: torrent.name, size, files: files.count(), infohash: torrent.infohash, bytes })
    }
}

/// The torrent file at a path.
pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_INFO_SIZE + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_INFO_SIZE {
        return Err(format!("{}: Torrent metadata exceeds 64 MiB", path.display()));
    }
    Ok(bytes)
}

impl Bridge {
    /// Get the torrent of a link from the peers that have it.
    pub async fn resolve(&self, magnet: &Magnet, cancel: &DownloadCancel) -> Result<Vec<u8>, String> {
        let _search = super::Count::new(&self.searches);
        let session = self.session().await?;
        let mut link = format!("magnet:?xt=urn:btih:{}", hex::encode(magnet.infohash));
        for tracker in swarm::public_trackers(&magnet.trackers).await {
            link.push_str("&tr=");
            link.extend(url::form_urlencoded::byte_serialize(tracker.as_bytes()));
        }
        let options = AddTorrentOptions {
            list_only: true,
            initial_peers: Some(self.opts.initial_peers.clone()).filter(|peers| !peers.is_empty()),
            ..Default::default()
        };
        let found = tokio::select! {
            _ = cancel.cancelled() => return Err(DOWNLOAD_CANCELLED.into()),
            _ = tokio::time::sleep(SEARCH) => {
                return Err("No BitTorrent peer with this torrent answered. Try again later, or open its .torrent file.".into());
            }
            found = session.add_torrent(AddTorrent::from_url(link), Some(options)) => found.map_err(|e| format!("{e:#}"))?,
        };
        let AddTorrentResponse::ListOnly(found) = found else {
            return Err("The BitTorrent client did not list the torrent".into());
        };
        // Keep the trackers as the link has them. The client got the addresses they have now.
        let info = bencode::parse_torrent(&found.torrent_bytes)?.info;
        let torrent = bencode::torrent_file(&info, &magnet.trackers)?;
        if bencode::parse_torrent(&torrent)?.infohash != magnet.infohash {
            return Err("The torrent that peers sent does not match the link".into());
        }
        Ok(torrent)
    }
}

impl Nova {
    pub fn read_torrent(&self, path: &Path) -> Result<Torrent, String> {
        Torrent::read(read_file(path)?).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Get the torrent of a magnet link from BitTorrent peers.
    pub fn fetch_torrent(&self, magnet: &Magnet, cancel: &DownloadCancel) -> Result<Torrent, String> {
        if !extensions::is_enabled(&self.profile, BITTORRENT) {
            return Err("Enable the BitTorrent bridge in Settings to open magnet links.".into());
        }
        Torrent::read(self.runtime()?.block_on(self.bridge.resolve(magnet, cancel))?)
    }

    /// Add a torrent to an index of your own, unless it is there already. Returns its entry, and whether it is new.
    pub fn add_torrent(&self, id: &str, torrent: &Torrent) -> Result<(Hit, bool), String> {
        let path = self.torrent_index(id)?;
        // The torrent can be there already with fewer trackers.
        let parsed = bencode::parse_torrent(&torrent.bytes)?;
        super::ledger::separate(&self.profile, &parsed.infohash, parsed.trackers, parsed.private)?;
        let find = || index::with_torrent(&path, &hex::encode(&torrent.infohash));
        let (file, new) = match find()? {
            Some(file) => (file, false),
            None => {
                let none = Default::default();
                let row = super::import(&self.files, &torrent.bytes, &none)?;
                self.insert(&path, &Reader::Plain, vec![row], &none, Default::default())?;
                (find()?.ok_or("The torrent was not added")?, true)
            }
        };
        Ok((Hit { index_id: id.into(), index_name: index::meta(&path)?.name, version: None, file }, new))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::BridgeOptions;

    const HASH: &str = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";

    #[test]
    fn magnet_links_are_read_in_all_their_forms() {
        let hash: [u8; 20] = hex::decode(HASH).unwrap().try_into().unwrap();
        let full = Magnet::parse(&format!(
            "magnet:?xt=urn:btih:{HASH}&dn=Some+files%0A%20here&tr=udp%3A%2F%2Ftracker.example%3A80&tr.2=https://b.example/x"
        ))
        .unwrap();
        assert_eq!((full.infohash, full.name.as_str()), (hash, "Some files here"));
        assert_eq!(full.trackers, ["udp://tracker.example:80", "https://b.example/x"]);
        let base32 = data_encoding::BASE32.encode(&hash);
        for link in [
            format!("MAGNET:?xt=urn:btih:{}", HASH.to_uppercase()),
            format!("magnet:?dn=&xt=URN:BTIH:{base32}"),
            format!("magnet:?xt.1=urn:btmh:1220aa&xt.2=urn:btih:{}", base32.to_lowercase()),
        ] {
            let magnet = Magnet::parse(&link).unwrap();
            assert_eq!(magnet, Magnet { infohash: hash, name: String::new(), trackers: vec![] }, "{link}");
        }
        assert!(Magnet::parse("magnet:?xt=urn:btmh:1220aa").unwrap_err().contains("v2"));
        for bad in
            ["", "nova:index:1", "magnet:", "magnet:?xt=urn:btih:12", "magnet:?xt=urn:sha1:12", "https://a.example"]
        {
            assert!(Magnet::parse(bad).is_err(), "{bad}");
        }
        let many = (0..500).map(|i| format!("&tr=udp://{i}.example")).collect::<String>();
        assert_eq!(Magnet::parse(&format!("magnet:?xt=urn:btih:{HASH}{many}")).unwrap().trackers.len(), TRACKERS);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_magnet_link_becomes_the_torrent_that_a_peer_has() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("a.txt"), vec![7; 40_000]).unwrap();
        std::fs::write(shared.join("b.txt"), b"hello").unwrap();
        let options = BridgeOptions { listen: true, disable_dht: true, ..Default::default() };
        let seeder = Bridge::with_options(&dir.path().join("seed"), options);
        let session = seeder.session().await.unwrap();
        let (created, _handle) = session
            .create_and_serve_torrent(
                &shared,
                librqbit::CreateTorrentOptions { name: Some("shared"), trackers: vec![], piece_length: Some(16384) },
            )
            .await
            .unwrap();
        let hash = bencode::parse_torrent(&created.as_bytes().unwrap()).unwrap().infohash;
        let port = session.listen_addr().unwrap().port();
        let peer = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        let bridge = Bridge::with_options(
            &dir.path().join("client"),
            BridgeOptions { initial_peers: vec![peer], disable_dht: true, ..Default::default() },
        );
        // A tracker on this machine is not asked, and stays in the torrent.
        let tracker = "http://127.0.0.1:9/announce";
        let magnet = Magnet::parse(&format!("magnet:?xt=urn:btih:{}&tr={tracker}", hex::encode(&hash))).unwrap();
        let bytes = bridge.resolve(&magnet, &DownloadCancel::new()).await.unwrap();
        assert_eq!(bencode::parse_torrent(&bytes).unwrap().trackers, [tracker]);
        let torrent = Torrent::read(bytes).unwrap();
        assert_eq!((torrent.name.as_str(), torrent.size, torrent.files), ("shared", 40_005, 2));
        assert_eq!(torrent.infohash, hash);
        // Nothing is downloaded by looking.
        assert_eq!(bridge.session().await.unwrap().with_torrents(|torrents| torrents.count()), 0);

        // One that nobody has can be given up.
        let other = Magnet::parse(&format!("magnet:?xt=urn:btih:{HASH}")).unwrap();
        let cancel = DownloadCancel::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stop.cancel();
        });
        let result = tokio::time::timeout(Duration::from_secs(20), bridge.resolve(&other, &cancel)).await.unwrap();
        assert_eq!(result.unwrap_err(), DOWNLOAD_CANCELLED);
        bridge.stop().await;
        seeder.stop().await;
    }

    #[test]
    fn a_torrent_is_added_once() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let id = node.create_index("Torrents").unwrap().id;
        let file = dir.path().join("sample.torrent");
        std::fs::write(&file, bencode::tests::sample_torrent()).unwrap();
        let torrent = node.read_torrent(&file).unwrap();
        assert!(node.add_torrent(&id, &torrent).unwrap_err().contains("BitTorrent bridge"));
        node.set_extension(BITTORRENT, true).unwrap();
        let (hit, new) = node.add_torrent(&id, &torrent).unwrap();
        assert!(new && hit.index_id == id && hit.index_name == "Torrents");
        assert_eq!((&hit.file.name, hit.file.size), (&torrent.name, torrent.size));
        let (again, new) = node.add_torrent(&id, &torrent).unwrap();
        assert_eq!((again, new), (hit, false));
        assert!(node.read_torrent(&dir.path().join("none.torrent")).unwrap_err().contains("none.torrent"));
    }
}
