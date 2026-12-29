//! Torrent files and magnet links that Nova was asked to open.
use super::*;
use crate::view::{duration, size};
use nova_core::{Magnet, Torrent, BITTORRENT};

const TITLE: &str = "Open torrent";
enum Opened {
    File(Torrent),
    Link(Magnet),
}

impl Opened {
    fn read(node: &Nova, what: &str) -> Result<Self, String> {
        if crate::system::is_magnet(what) {
            Magnet::parse(what).map(Self::Link)
        } else {
            node.read_torrent(what.as_ref()).map(Self::File)
        }
    }
}

impl Controller {
    pub(super) fn open_torrent(&mut self, ui: &dyn Ui, what: &str) {
        let opened = match Opened::read(&self.node, what) {
            Ok(opened) => opened,
            Err(e) => return ui.alert(TITLE, &e),
        };
        match self.turn_on_torrents(ui) {
            Ok(true) => (),
            Ok(false) => return,
            Err(e) => return ui.alert(TITLE, &e),
        }
        let name = match &opened {
            Opened::File(t) => format!("Opening {}", t.name),
            Opened::Link(m) if !m.name.is_empty() => format!("Looking for {}", m.name),
            Opened::Link(_) => "Looking for torrent metadata".to_string(),
        };
        self.sought = None;
        self.target = Location { page: Page::Transfers, ..Default::default() };
        self.refresh(true);
        self.start_job(&name, "", move |_, node, _| {
            let torrent = match opened {
                Opened::File(torrent) => torrent,
                Opened::Link(magnet) => node.fetch_torrent(&magnet, &DownloadCancel::new())?,
            };
            Ok(Outcome::Torrent(Box::new(node.torrent_download(&torrent)?)))
        });
    }

    /// Whether the bridge is on. It tells others which torrents are of interest, so it takes a yes.
    fn turn_on_torrents(&self, ui: &dyn Ui) -> Result<bool, String> {
        if self.node.extensions()?.iter().any(|e| e.id == BITTORRENT && e.enabled) && !self.node.private_peers_only()? {
            return Ok(true);
        }
        if self.node.private_peers_only()? {
            return Err("Torrents need peers outside of your group. Turn off “Private peers only” in Settings > Peers to open them.".into());
        }
        let hint = "Nova will fetch and seed torrents. Trackers and BitTorrent peers can see your IP address and which torrents you open. You can turn off BitTorrent in Settings > Bridges.";
        if !ui.confirm("Turn on the BitTorrent bridge?", hint, "Turn on") {
            return Ok(false);
        }
        self.node.set_extension(BITTORRENT, true)?;
        Ok(true)
    }
}

fn activity(status: nova_core::TorrentStatus) -> Vec<metadata::Shown> {
    use metadata::Shown;
    let unknown = match status.state {
        "Downloading" => "Estimating…",
        "Seeding" => "No time limit",
        _ => "—",
    };
    let mut rows = vec![
        Shown::field("BitTorrent", status.state),
        Shown::field("Time left", status.time_left_seconds.map(duration).unwrap_or_else(|| unknown.into())),
        Shown::field("Ratio", format!("{:.3}", status.ratio)),
        Shown::field("Uploaded", size(status.uploaded)),
        Shown::field("Time seeded", duration(status.seeded_seconds)),
        Shown::field("Connected peers", status.peers.len().to_string()),
    ];
    if let Some(sources) = status.discovery {
        let on = |v| if v { "Enabled" } else { "Off" };
        rows.push(Shown::field("Peers found", sources.seen.to_string()));
        rows.push(Shown::field("Connecting", sources.connecting.to_string()));
        rows.push(Shown::field(
            "DHT",
            match sources.dht_nodes {
                Some(0) => "Connecting…".into(),
                Some(n) => format!("{n} nodes"),
                None => "Off".into(),
            },
        ));
        rows.push(Shown::field("Peer exchange", on(sources.pex)));
        rows.push(Shown::field("Local discovery", on(sources.local_discovery)));
        rows.push(Shown::field("Tracker endpoints", sources.tracker_endpoints.to_string()));
    }
    rows.extend(status.peers.into_iter().map(|p| Shown::field("Peer", p)));
    rows.push(Shown::field("Trackers", status.trackers.len().to_string()));
    rows.extend(status.trackers.into_iter().map(|t| Shown::field("Tracker", t)));
    rows
}

fn peer_rows(peers: Vec<nova_core::Peer>) -> Vec<metadata::Shown> {
    peers
        .into_iter()
        .map(|peer| {
            let identity = if peer.bridge.is_some() {
                peer.id.clone()
            } else {
                format!("Nova · {}…", peer.id.chars().take(16).collect::<String>())
            };
            let client = if peer.client == "Unknown" || peer.client == "Nova" {
                String::new()
            } else {
                format!(" · {}", peer.client)
            };
            let name = if peer.addr.is_empty() { "Direct peer".into() } else { peer.addr };
            metadata::Shown::field(
                name,
                format!(
                    "↓ {}/s    ↑ {}/s    ·    {identity}{client}",
                    size(peer.download_rate),
                    size(peer.upload_rate)
                ),
            )
        })
        .collect()
}

impl Controller {
    pub(super) fn refresh_activity(&mut self) {
        let Some(shared) = &self.detail else {
            self.peer_scope = None;
            return;
        };
        let detail = shared.borrow();
        let Some(hit) = detail.hit.as_ref().filter(|h| h.file.index().is_none()) else { return };
        if self.reading_activity == Some(detail.id) || detail.loading() {
            return;
        }
        let (id, hit, node, bus) = (detail.id, hit.clone(), self.node.clone(), self.bus.clone());
        let scope = self.peer_scope.as_ref().filter(|(key, _)| *key == id).map(|(_, s)| s.clone());
        let members = detail.tree().map(|tree| tree.files.clone()).unwrap_or_default();
        self.reading_activity = Some(id);
        std::thread::spawn(move || {
            let scope = scope.unwrap_or_else(|| Arc::new(node.peer_scope(&hit, &members)));
            let peers = match node.item_peers(&scope) {
                Ok(peers) => peer_rows(peers),
                Err(e) => vec![metadata::Shown::field("Peers", e)],
            };
            let rows = match node.torrent_status(&hit) {
                Ok(Some(status)) => activity(status),
                Ok(None) => vec![],
                Err(e) => vec![metadata::Shown::field("BitTorrent", e)],
            };
            bus.send(Event::ItemActivity(id, scope, rows, peers));
        });
    }

    fn allow_seeding(&self, ui: &dyn Ui) -> bool {
        self.turn_on_torrents(ui).unwrap_or_else(|e| {
            ui.alert("Seed existing data", &e);
            false
        })
    }

    pub(super) fn seed_existing(&mut self, ui: &dyn Ui, hit: Hit) {
        let folder = hit.file.is_folder();
        let pick = if folder { "Choose the folder containing the listed files." } else { "Choose the matching file." };
        let hint = format!(
            "{}\n{pick} Nova verifies every piece and seeds from the selected location. Keep the files connected and unchanged.",
            hit.file.name
        );
        if !ui.confirm("Seed existing data", &hint, if folder { "Choose folder…" } else { "Choose file…" }) {
            return;
        }
        let Some(data) = ui.files(if folder { Action::AddFolder } else { Action::SeedExisting }).pop() else { return };
        if !self.allow_seeding(ui) {
            return;
        }
        self.job("Verifying torrent", move |node, _| {
            node.seed_existing(&hit, &data)?;
            Ok(Outcome::Message(format!("Verified “{}” for seeding", hit.file.name)))
        });
    }

    pub(super) fn create_torrent(&mut self, ui: &dyn Ui, id: String) {
        let fields = [
            Field::Choice("Source", vec!["File".into(), "Folder".into()]),
            Field::Text("Tracker URLs (optional)", ""),
            Field::Check("Private torrent", false),
            Field::Check("Add to this index and seed in place", false),
        ];
        let hint = "Separate trackers with spaces. Everyone with the .torrent file can read the full URLs. A private torrent requires a tracker and prevents publishing this index if added.";
        let Some(input) = ui.form("Create torrent", hint, &fields, "Choose data…") else { return };
        let folder = input[0] == "Folder";
        let trackers: Vec<_> = input[1].split_whitespace().map(String::from).collect();
        let (private, seed) = (input[2] == "true", input[3] == "true");
        let Some(data) = ui.files(if folder { Action::AddFolder } else { Action::CreateTorrent }).pop() else { return };
        let Some(name) = data.file_name() else { return };
        let name = format!("{}.torrent", name.to_string_lossy());
        let Some(path) = ui.key_file("Save new torrent", Some(&name)) else { return };
        if seed && !self.allow_seeding(ui) {
            return;
        }
        self.job("Creating torrent", move |node, _| {
            let torrent = Torrent::create(&data, &path, &trackers, private)?;
            if seed {
                let (hit, _) = node.add_torrent(&id, &torrent)?;
                node.seed_existing(&hit, &data)?;
            }
            Ok(Outcome::Message(format!("Created {}", path.display())))
        });
    }
}
