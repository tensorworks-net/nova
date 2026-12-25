//! Torrent files and magnet links that Nova was asked to open.
use super::*;
use crate::view::size;
use nova_core::{Magnet, Torrent, BITTORRENT};

const TITLE: &str = "Open torrent";
/// The index that torrents go in unless another one is chosen.
const INDEX: &str = "Torrents";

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

    fn about(&self) -> String {
        match self {
            Self::File(torrent) => {
                let files = if torrent.files == 1 { "1 file".into() } else { format!("{} files", torrent.files) };
                format!("{}\n{files}  ·  {}", torrent.name, size(torrent.size))
            }
            Self::Link(magnet) if magnet.name.is_empty() => "Nova asks BitTorrent peers for the list of files.".into(),
            Self::Link(magnet) => format!("{}\nNova asks BitTorrent peers for the list of files.", magnet.name),
        }
    }
}

impl Controller {
    /// Any website can have a magnet link opened, so nothing is asked of peers before a yes.
    pub(super) fn open_torrent(&mut self, ui: &dyn Ui, what: &str) {
        let opened = match Opened::read(&self.node, what) {
            Ok(opened) => opened,
            Err(e) => return ui.alert(TITLE, &e),
        };
        if let Err(e) = self.turn_on_torrents(ui).and_then(|on| if on { Ok(()) } else { Err(String::new()) }) {
            if !e.is_empty() {
                ui.alert(TITLE, &e);
            }
            return;
        }
        let places = match self.torrent_indexes() {
            Ok(places) => places,
            Err(e) => return ui.alert(TITLE, &e),
        };
        let names = places.iter().map(|(_, name)| name.clone()).collect();
        let fields = [Field::Choice("Add to index", names), Field::Check("Download now", true)];
        let Some(values) = ui.form(TITLE, &opened.about(), &fields, "Add") else { return };
        let place = places.into_iter().find(|(_, name)| *name == values[0]);
        let (place, download) = (place.and_then(|(id, _)| id), values[1] == "true");
        let name = if matches!(opened, Opened::Link(_)) { "Looking for the torrent" } else { "Adding torrent" };
        self.start_job(name, "", move |_, node, _| {
            let torrent = match opened {
                Opened::File(torrent) => torrent,
                Opened::Link(magnet) => node.fetch_torrent(&magnet, &DownloadCancel::new())?,
            };
            let id = match place {
                Some(id) => id,
                None => node.create_index(INDEX)?.id,
            };
            let (hit, new) = node.add_torrent(&id, &torrent)?;
            let status = if new { "Added to" } else { "Already in" };
            let status = format!("{status} “{}”", hit.index_name);
            Ok(Outcome::Torrent { hit: Box::new(hit), download, status })
        });
    }

    /// Whether the bridge is on. It tells others which torrents are of interest, so it takes a yes.
    fn turn_on_torrents(&self, ui: &dyn Ui) -> Result<bool, String> {
        if self.node.extensions()?.iter().any(|e| e.id == BITTORRENT && e.enabled) && !self.node.private_peers_only()? {
            return Ok(true);
        }
        if self.node.private_peers_only()? {
            return Err("Torrents need peers outside of your group. Turn off “Private peers only” in Settings > Network to open them.".into());
        }
        let hint = "Nova needs it to open torrents. Trackers and BitTorrent peers then see your IP address and which torrents you open. You can turn it off in Settings > Network.";
        if !ui.confirm("Turn on the BitTorrent bridge?", hint, "Turn on") {
            return Ok(false);
        }
        self.node.set_extension(BITTORRENT, true)?;
        Ok(true)
    }

    /// Your indexes that can hold torrents, by the names to choose from. The usual one is first, and has no ID if it
    /// is still to be created.
    pub(super) fn torrent_indexes(&self) -> Result<Vec<(Option<String>, String)>, String> {
        let mut own = self.node.indexes()?;
        own.retain(|index| !index.peered && !index.encrypted);
        own.sort_by_key(|index| (index.name != INDEX, index.name.to_lowercase()));
        let mut places = vec![];
        if own.first().is_none_or(|index| index.name != INDEX) {
            places.push((None, format!("{INDEX} (new)")));
        }
        for index in own {
            let taken = places.iter().any(|(_, name)| *name == index.name);
            let name = if taken { format!("{} ({})", index.name, index.id) } else { index.name };
            places.push((Some(index.id), name));
        }
        Ok(places)
    }
}
