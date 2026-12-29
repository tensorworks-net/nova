mod torrents;
use super::locations::{edit, edit_storage};
use super::{
    keys, reveal, Bus, Controller, DownloadCancel, DownloadLocation, Editor, Event, Field, Grid, Limit, Nova, Outcome,
    Told, Ui,
};
use crate::limit::{amount, space};
use crate::preview;
use crate::system;
use crate::view::Action;
use nova_core::replication::{PreservationLocation, PreservationUsage};
use nova_core::{Bandwidth, PeerAssistance, StoredKey, MIN_BANDWIDTH};
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc};

const ADD: &str = "Add…";
const EDIT: &str = "Edit…";
const DEFAULT: &str = "Make default";
const REMOVE: &str = "Remove";
const OPEN: &str = "Open config folder";
const NEW_ID: &str = "Generate new ID";
const NEW_KEY: &str = "Generate key…";
const DETAILS: &str = "Details…";
const EXPORT: &str = "Export…";
const IMPORT: &str = "Import…";

const SECTIONS: &[&str] = &[
    "General",
    "Downloads",
    "Preservation",
    "Bandwidth",
    "Bridges",
    "Peers",
    "Keys",
    "Previews",
    "Connection",
    "Seeding Limits",
    "BitTorrent",
];
const GENERAL: usize = 0;
const DOWNLOADS: usize = 1;
const PRESERVATION: usize = 2;
const BANDWIDTH: usize = 3;
const BRIDGES: usize = 4;
const PEERS: usize = 5;
const KEYS: usize = 6;
const PREVIEWS: usize = 7;
const CONNECTION: usize = 8;
const SEEDING: usize = 9;
const TORRENTS: usize = 10;

/// The sections of a settings window. Changes wait here until the user saves.
pub trait Pages {
    fn title(&self) -> &str {
        Action::Settings.label()
    }
    fn size(&self) -> (i32, i32) {
        (760, 452)
    }
    fn margin(&self) -> i32 {
        16
    }
    /// Without it the window only closes.
    fn saves(&self) -> bool {
        true
    }
    fn ok(&self) -> &str {
        "Save"
    }
    /// Whether the sections are tabs, instead of a side menu.
    fn tabs(&self) -> bool {
        false
    }
    /// A button apart from the ones that end the window. It reports a press like those in a section.
    fn aside(&self) -> Option<&str> {
        None
    }
    /// Whether a button ended the window.
    fn done(&self) -> bool {
        false
    }
    /// Turns true when `update` has something to show.
    fn news(&self) -> Option<Arc<AtomicBool>> {
        None
    }
    fn update(&mut self) {}
    /// An action in [`Field::History`], which is always alone in its section.
    fn told(&mut self, _: &dyn Ui, _: Told) {}
    /// A single section fills the window without a navigation menu.
    fn names(&self) -> &'static [&'static str];
    fn hint(&self, section: usize) -> &str;
    fn fields(&self, section: usize) -> Vec<Field<'_>>;
    /// Take the values of a section before leaving it.
    fn keep(&mut self, section: usize, values: Vec<String>);
    fn press(&mut self, ui: &dyn Ui, section: usize, button: &str);
    /// Validate before saving. An error names the section to correct.
    fn check(&mut self, ui: &dyn Ui) -> Result<(), usize>;
}

#[derive(Clone, PartialEq)]
struct Values {
    launch: bool,
    /// What the system opens with Nova, as in [`system::Kind::ALL`].
    opens: [bool; 3],
    downloads: Vec<DownloadLocation>,
    storage: Vec<PreservationLocation>,
    limit: String,
    bandwidth: [String; 2],
    estimate_peers: bool,
    private_peers_only: bool,
    autonat: bool,
    relay: bool,
    max_circuits: String,
    circuit_kib: String,
    bridges: Vec<bool>,
    port: String,
    torrent: torrents::Draft,
    new_id_on_start: bool,
}

impl Values {
    fn assistance(&self) -> Result<PeerAssistance, String> {
        let help = PeerAssistance {
            autonat: self.autonat,
            relay: self.relay,
            max_circuits: self.max_circuits.trim().parse().unwrap_or(0),
            circuit_kib: self.circuit_kib.trim().parse().unwrap_or(0),
        };
        help.validate()?;
        Ok(help)
    }
}

pub struct Settings {
    bridges: Grid,
    bridge_ids: Vec<&'static str>,
    node: Arc<Nova>,
    bus: Bus,
    system: PathBuf,
    config: PathBuf,
    config_text: String,
    usage: Vec<PreservationUsage>,
    allocation: crate::graph::Allocation,
    by_index: Grid,
    peer_id: String,
    keys: Vec<StoredKey>,
    keys_hint: String,
    /// Changes to keys and previews are made at once, not on save.
    keys_changed: bool,
    saved: Values,
    now: Values,
    forget: Vec<PathBuf>,
    /// Preserved data is on its way to other locations.
    moving: bool,
    previews: Vec<preview::Handler>,
    selected: [usize; 4],
    lists: [Grid; 4],
    /// Sliders for storage in all locations and for speeds.
    scales: [Limit; 2],
    section: usize,
}

fn speed(scale: &Limit, text: &str) -> Result<Option<u64>, String> {
    let speed = scale.parse(text)?;
    if speed.is_some_and(|n| n < MIN_BANDWIDTH) {
        return Err(format!("Use at least {}.", scale.text(0)));
    }
    Ok(speed)
}

fn port(text: &str) -> Result<u16, String> {
    text.parse()
        .ok()
        .filter(|port| nova_core::TORRENT_PORTS.contains(port))
        .ok_or("Choose a port from 1024 to 65534.".into())
}

fn allocation(
    mut report: nova_core::replication::Report,
    names: std::collections::HashMap<String, String>,
    estimated: bool,
) -> (crate::graph::Allocation, Grid) {
    use crate::graph::{index_color, Allocation, SHARED};
    let mut parts = Vec::new();
    let mut rows = Vec::new();
    let mut unassigned = report.used;
    let budgets = if report.datasets.is_empty() {
        None
    } else {
        report.datasets.iter().try_fold(0u64, |sum, item| sum.checked_add(item.policy.budget?))
    };
    report.datasets.sort_by_key(|item| std::cmp::Reverse(item.used));
    for (i, item) in report.datasets.into_iter().enumerate() {
        let name = names.get(&item.index_id).cloned().unwrap_or_else(|| "Unfollowed index".into());
        rows.push([name, crate::view::short(&item.index_id).into(), space(item.used)]);
        unassigned = unassigned.saturating_sub(item.used);
        parts.push((item.used, index_color(i)));
    }
    if unassigned > 0 {
        rows.push(["Shared or other storage".into(), String::new(), space(unassigned)]);
        parts.push((unassigned, SHARED));
    }
    let mut grid = Grid::new(&[("Index", 0), ("Index ID", 142), ("Used", 110)], rows);
    grid.colors = parts.iter().map(|p| p.1).collect();
    (Allocation { parts, locations: None, budgets, estimated }, grid)
}

impl Settings {
    pub(super) fn load(node: Arc<Nova>, bus: Bus, moving: bool) -> Result<Self, String> {
        let usage = node.preservation_usage()?;
        // A full count fails while a drive is offline, which is when this window is needed.
        let (report, estimated) = match node.preservation_breakdown() {
            Ok(report) => (report, false),
            Err(_) => (node.replication_snapshot()?, true),
        };
        // A key that cannot be read is replaced or imported here, so it must not keep the window closed.
        let identity = node.peer_identity();
        let bandwidth = node.bandwidth()?;
        let extensions = node.extensions()?;
        let rows = extensions.iter().map(|e| {
            let description = match e.id {
                nova_core::BITTORRENT => "Download missing pieces and seed verified torrents.",
                nova_core::USENET => "Fetch articles from your Usenet provider over TLS.",
                "ed2k" => "Queue an exact file hash in aMule.",
                "ipfs" => "Retrieve a file by its content ID through Kubo.",
                "dc" => "Queue a file by its Tiger Tree Hash in AirDC++.",
                "http" => "Download verified files from web mirrors.",
                "soulseek" => "Queue a specific user’s file through slskd.",
                "gnutella2" => "Fetch a file by SHA-1 from configured peers.",
                _ => e.description,
            };
            [e.name.to_owned(), description.to_owned()]
        });
        let mut bridges = Grid::new(&[("Bridge", 204), ("Description", 0)], rows);
        bridges.check_height = Some(300);
        let scales = [Limit::storage(None), Limit::speed()];
        let torrent = node.torrent_settings()?;
        let help = node.peer_assistance()?;
        let values = Values {
            launch: system::launches(),
            opens: system::Kind::ALL.map(|kind| system::opens(kind, node.directory())),
            downloads: node.download_locations()?,
            storage: usage.iter().map(|item| item.location.clone()).collect(),
            limit: scales[0].show(report.limit),
            bandwidth: [bandwidth.download, bandwidth.upload].map(|n| scales[1].show(n)),
            estimate_peers: node.peer_estimation_enabled()?,
            private_peers_only: node.private_peers_only()?,
            autonat: help.autonat,
            relay: help.relay,
            max_circuits: help.max_circuits.to_string(),
            circuit_kib: help.circuit_kib.to_string(),
            bridges: extensions.iter().map(|e| e.configured).collect(),
            port: node.torrent_port()?.to_string(),
            torrent: torrents::Draft::new(torrent),
            new_id_on_start: identity.as_ref().is_ok_and(|i| i.new_id_on_start),
        };
        let config = std::path::absolute(node.directory()).map_err(|e| e.to_string())?;
        let names =
            node.followed()?.into_iter().map(|i| (i.index_id, i.name)).collect::<std::collections::HashMap<_, _>>();
        let (allocation, by_index) = allocation(report, names, estimated);
        let mut settings = Self {
            bridges,
            bridge_ids: extensions.iter().map(|e| e.id).collect(),
            system: node.default_downloads_dir(),
            config_text: config.to_string_lossy().into_owned(),
            config,
            usage,
            allocation,
            by_index,
            peer_id: identity.map_or_else(|e| e, |i| i.peer_id),
            keys: node.all_keys()?,
            keys_hint: keys::hint(&node),
            keys_changed: false,
            saved: values.clone(),
            now: values,
            forget: vec![],
            moving,
            previews: preview::Library::load(node.directory()).handlers().to_vec(),
            selected: [0; 4],
            lists: Default::default(),
            scales,
            section: 0,
            node,
            bus,
        };
        settings.describe();
        Ok(settings)
    }

    fn describe(&mut self) {
        let downloads = self.now.downloads.iter().enumerate().map(|(i, item)| {
            [(if i == 0 { "Yes" } else { "" }).into(), item.alias.clone(), item.path.display().to_string()]
        });
        let storage = self.now.storage.iter().map(|item| {
            let used = match self.usage.iter().find(|u| u.location.path == item.path) {
                Some(PreservationUsage { used: Some(n), .. }) => space(*n),
                Some(_) => "Offline".into(),
                None => "New".into(),
            };
            let cap = item.limit.map_or_else(|| "No limit".into(), amount);
            [used, cap, item.path.display().to_string()]
        });
        self.scales[0] = Limit::storage(
            self.now.storage.iter().filter_map(|item| nova_core::drive_size(&item.path)).reduce(u64::saturating_add),
        );
        self.allocation.locations = self.now.storage.iter().try_fold(0u64, |sum, loc| sum.checked_add(loc.limit?));
        self.scales[0].allocation = Some(Arc::new(self.allocation.clone()));
        self.lists = [
            Grid::new(&[("Default", 76), ("Alias", 132), ("Path", 0)], downloads),
            Grid::new(&[("Used", 98), ("Limit", 106), ("Path", 0)], storage),
            keys::grid(&self.keys),
            Grid::new(
                &[("Name", 150), ("Shows", 0)],
                self.previews.iter().map(|handler| [handler.name().to_owned(), handler.shows()]),
            ),
        ];
        for (at, list) in self.selected.iter_mut().zip(&self.lists) {
            *at = (*at).min(list.rows.len().saturating_sub(1));
        }
    }

    fn press_keys(&mut self, ui: &dyn Ui, button: &str) {
        let node = &self.node;
        let changed = match button {
            NEW_KEY => keys::generate(ui, node),
            DETAILS => self.keys.get(self.selected[2]).and_then(|key| keys::details(ui, node, key)),
            EXPORT => {
                keys::export(ui, node, &self.keys);
                None
            }
            IMPORT => keys::import(ui, node),
            _ => None,
        };
        let Some(select) = changed else { return };
        self.keys_changed = true;
        match node.all_keys() {
            Ok(keys) => self.keys = keys,
            Err(e) => ui.alert("Keys", &e),
        }
        if let Some(at) = self.keys.iter().position(|k| k.id == select) {
            self.selected[2] = at;
        }
        self.describe();
    }

    /// Previews are added and removed at once, not on save.
    fn press_previews(&mut self, ui: &dyn Ui, button: &str) {
        let profile = self.node.directory();
        let done = if button == ADD {
            let Some(folder) = ui.files(Action::AddFolder).pop() else { return };
            preview::add(profile, &folder).map(Some)
        } else {
            let Some(handler) = self.previews.get(self.selected[3]) else { return };
            preview::remove(handler).map(|()| None)
        };
        self.previews = preview::Library::load(profile).handlers().to_vec();
        match done {
            Ok(Some(name)) => self.selected[3] = self.previews.iter().position(|p| p.name() == name).unwrap_or(0),
            Ok(None) => (),
            Err(error) => ui.alert("Previews", &error),
        }
        self.keys_changed = true;
        self.describe();
    }

    fn save(&mut self, cancel: &DownloadCancel, moved: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        let (node, now, was) = (&self.node, &self.now, &self.saved);
        if now.launch != was.launch {
            system::launch_at_login(now.launch)?;
        }
        if now.downloads != was.downloads {
            node.set_download_locations(&now.downloads)?;
        }
        if now.bandwidth != was.bandwidth {
            node.set_bandwidth(Bandwidth {
                download: speed(&self.scales[1], &now.bandwidth[0])?,
                upload: speed(&self.scales[1], &now.bandwidth[1])?,
            })?;
        }
        if now.torrent != was.torrent {
            node.set_torrent_settings(now.torrent.parse().map_err(|(_, e)| e)?)?;
        }
        if now.port != was.port {
            node.set_torrent_port(port(&now.port)?)?;
        }
        if now.new_id_on_start != was.new_id_on_start {
            node.set_new_peer_id_on_start(now.new_id_on_start)?;
        }
        let help = now.assistance()?;
        if help != was.assistance()? {
            node.set_peer_assistance(help)?;
        }
        if now.private_peers_only != was.private_peers_only {
            node.set_private_peers_only(now.private_peers_only)?;
        }
        if now.estimate_peers != was.estimate_peers {
            node.set_peer_estimation(now.estimate_peers)?;
        }
        for ((id, &on), &before) in self.bridge_ids.iter().zip(&now.bridges).zip(&was.bridges) {
            if on != before {
                node.set_extension(id, on)?;
            }
        }
        // Late, as the user may have to go to the settings of the system for these.
        for (i, kind) in system::Kind::ALL.into_iter().enumerate() {
            let on = self.now.opens[i];
            if on != self.saved.opens[i] {
                system::set_opens(kind, on, self.node.directory())?;
                self.saved.opens[i] = on;
            }
        }
        // Last, as moving the data can take hours. The user can open Settings again meanwhile.
        if self.now.storage != self.saved.storage {
            self.node.move_preservation(&self.now.storage, &self.forget, cancel, moved)?;
        }
        if self.now.limit != self.saved.limit {
            self.node.replication_limit(self.scales[0].parse(&self.now.limit)?)?;
        }
        Ok(())
    }
}

impl Pages for Settings {
    fn size(&self) -> (i32, i32) {
        (910, 622)
    }
    fn margin(&self) -> i32 {
        10
    }
    fn names(&self) -> &'static [&'static str] {
        SECTIONS
    }

    fn hint(&self, section: usize) -> &str {
        match section {
            GENERAL if cfg!(target_os = "macos") => "At startup, Nova opens in the menu bar and shares your files.",
            GENERAL => "At startup, Nova opens in the tray and shares your files.",
            PRESERVATION if self.moving => "Nova is moving preserved data. Transfers shows how far it is.",
            PRESERVATION => "A lower limit can remove volunteer copies.",
            BANDWIDTH => "All transfers share these limits.",
            CONNECTION => "UPnP applies to Nova and enabled bridges on direct connections. Proxy passwords are stored unencrypted in this profile.",
            SEEDING => "Limits apply to each shared file or torrent. Use 0 to disable a limit.",
            BRIDGES if self.now.private_peers_only => "All bridges are paused. Turn off Private peers only in Peers to use them.",
            BRIDGES => "BitTorrent seeds verified downloads automatically. You can stop individual seeds or set Seeding Limits.",
            PEERS if self.now.private_peers_only => "Private mode pauses public peer assistance, bridges and peer estimates.",
            PEERS => "Private mode, a proxy or network binding pauses public peer assistance.",
            KEYS => &self.keys_hint,
            PREVIEWS => "A preview runs without network access and sees only the file that it shows.",
            _ => "",
        }
    }

    fn fields(&self, section: usize) -> Vec<Field<'_>> {
        let now = &self.now;
        let list =
            |label, i: usize| Field::List(label, &self.lists[i], self.selected[i], if i >= 2 { 220 } else { 116 });
        match section {
            GENERAL => {
                let opens = system::Kind::ALL.iter().zip(now.opens);
                let opens = opens.map(|(kind, on)| Field::Check(kind.label(), on));
                [Field::Check(system::LAUNCH, now.launch)]
                    .into_iter()
                    .chain(opens)
                    .chain([Field::Check("Estimate active peers", now.estimate_peers)])
                    .collect()
            }
            DOWNLOADS => vec![
                list("Download locations", 0),
                Field::Buttons(if now.downloads.len() == 1 { &[ADD, EDIT] } else { &[ADD, EDIT, DEFAULT, REMOVE] }),
                Field::Path("Config folder", &self.config_text),
                Field::Buttons(&[OPEN]),
            ],
            PRESERVATION => vec![
                Field::List("Preservation locations", &self.lists[1], self.selected[1], 92),
                Field::Buttons(if now.storage.len() == 1 { &[ADD, EDIT] } else { &[ADD, EDIT, REMOVE] }),
                Field::Limit("Limit for all locations", &now.limit, &self.scales[0]),
                Field::List("Storage by index", &self.by_index, usize::MAX, 112),
            ],
            BANDWIDTH => vec![
                Field::Limit("Download speed", &now.bandwidth[0], &self.scales[1]),
                Field::Limit("Upload speed", &now.bandwidth[1], &self.scales[1]),
            ],
            CONNECTION..=TORRENTS => now.torrent.fields(section, &now.port),
            BRIDGES => vec![Field::Checks("External bridges", &self.bridges, &now.bridges)],
            PEERS => vec![
                Field::Path("Peer ID", &self.peer_id),
                Field::Buttons(&[NEW_ID]),
                Field::Check("Generate a new peer ID on each restart", now.new_id_on_start),
                Field::Check("Private peers only", now.private_peers_only),
                Field::Heading("Help other public libp2p peers"),
                Field::Check("Test whether peers can receive connections (AutoNAT)", now.autonat),
                Field::Check("Relay traffic for up to 30 seconds per connection to help peers connect", now.relay),
                Field::Row("Simultaneous relay connections (1–16)", &now.max_circuits, Editor::Text),
                Field::Row("KiB per relay connection (64–4096)", &now.circuit_kib, Editor::Text),
            ],
            PREVIEWS => vec![
                list("Installed previews", 3),
                Field::Buttons(if self.previews.iter().any(|p| !p.is_built_in()) { &[ADD, REMOVE] } else { &[ADD] }),
            ],
            _ => vec![
                list("Signing, peering and encryption keys", 2),
                Field::Buttons(if self.keys.is_empty() {
                    &[NEW_KEY, IMPORT]
                } else {
                    &[NEW_KEY, DETAILS, EXPORT, IMPORT]
                }),
            ],
        }
    }

    fn keep(&mut self, section: usize, mut values: Vec<String>) {
        self.section = section;
        let now = &mut self.now;
        let on = |i: usize| values[i] == "true";
        let mut choose = |list: usize| {
            if let Some(i) = values[0].parse().ok().filter(|&i: &usize| i < self.lists[list].rows.len()) {
                self.selected[list] = i;
            }
        };
        match section {
            GENERAL => {
                now.launch = on(0);
                now.opens = [on(1), on(2), on(3)];
                now.estimate_peers = on(4);
            }
            DOWNLOADS => choose(0),
            PRESERVATION => {
                choose(1);
                now.limit = values[2].trim().to_owned();
            }
            BANDWIDTH => now.bandwidth = [values[0].trim().to_owned(), values[1].trim().to_owned()],
            CONNECTION..=TORRENTS => {
                if section == TORRENTS {
                    now.port = values[1].trim().into();
                }
                now.torrent.keep(section, &mut values);
            }
            BRIDGES => {
                if values[0].len() == now.bridges.len() {
                    for (on, bit) in now.bridges.iter_mut().zip(values[0].bytes()) {
                        *on = bit == b'1';
                    }
                }
            }
            PEERS => {
                now.new_id_on_start = on(2);
                now.private_peers_only = on(3);
                now.autonat = on(5);
                now.relay = on(6);
                now.max_circuits = values[7].trim().into();
                now.circuit_kib = values[8].trim().into();
            }
            PREVIEWS => choose(3),
            _ => choose(2),
        }
    }

    fn press(&mut self, ui: &dyn Ui, section: usize, button: &str) {
        match section {
            KEYS => return self.press_keys(ui, button),
            PREVIEWS => return self.press_previews(ui, button),
            _ => (),
        }
        let now = &mut self.now;
        match (section, button) {
            (TORRENTS, torrents::FILTER | torrents::DISCOVERY | torrents::QUEUE) => {
                now.torrent.edit_options(ui, button)
            }
            (TORRENTS, "Reload filter") => {
                match now.torrent.parse().map_err(|(_, e)| e).and_then(|mut o| {
                    o.load_filter(true)?;
                    Ok(o.ranges.len())
                }) {
                    Ok(n) => ui.alert("IP Filtering", &format!("{n} IP ranges loaded.")),
                    Err(e) => ui.alert("IP Filtering", &e),
                }
            }
            (TORRENTS, "Random") => {
                use rand::Rng;
                now.port = rand::thread_rng().gen_range(nova_core::TORRENT_PORTS).to_string();
            }
            (DOWNLOADS, OPEN) => {
                let (path, bus) = (self.config.clone(), self.bus.clone());
                std::thread::spawn(move || {
                    if let Err(e) = reveal(path, true) {
                        bus.send(Event::RevealFailed(e));
                    }
                });
            }
            (DOWNLOADS, ADD | EDIT) => {
                let (list, at) = (&mut now.downloads, &mut self.selected[0]);
                let editing = button == EDIT;
                let current = editing.then(|| &list[*at]);
                let Some((item, default)) = edit(ui, current, &self.system, editing && *at == 0) else { return };
                if editing {
                    list[*at] = item;
                } else {
                    *at = list.len();
                    list.push(item);
                }
                if default {
                    list.swap(0, *at);
                    *at = 0;
                }
            }
            (DOWNLOADS, DEFAULT) => now.downloads.swap(0, std::mem::take(&mut self.selected[0])),
            (DOWNLOADS, REMOVE) if now.downloads.len() > 1 => {
                now.downloads.remove(self.selected[0]);
            }
            (PRESERVATION, ADD | EDIT) => {
                let (list, at) = (&mut now.storage, &mut self.selected[1]);
                let editing = button == EDIT;
                let current = editing.then(|| &list[*at]);
                let Some(item) = edit_storage(ui, current, &self.config.join("replicas")) else { return };
                if editing {
                    list[*at] = item;
                } else {
                    *at = list.len();
                    list.push(item);
                }
            }
            (PRESERVATION, REMOVE) if now.storage.len() > 1 => {
                now.storage.remove(self.selected[1]);
            }
            (PEERS, NEW_ID) => match self.node.regenerate_peer_id() {
                Ok(identity) => self.peer_id = identity.peer_id,
                Err(e) => ui.alert(SECTIONS[PEERS], &e),
            },
            _ => (),
        }
        self.describe();
    }

    fn check(&mut self, ui: &dyn Ui) -> Result<(), usize> {
        if let Err(e) = self.scales[0].parse(&self.now.limit) {
            ui.alert("Volunteer storage limit", &e);
            return Err(PRESERVATION);
        }
        for text in &self.now.bandwidth {
            if let Err(e) = speed(&self.scales[1], text) {
                ui.alert("Bandwidth", &e);
                return Err(BANDWIDTH);
            }
        }
        if let Err(e) = self.now.assistance() {
            ui.alert("Peer assistance", &e);
            return Err(PEERS);
        }
        if let Err((section, e)) = self.now.torrent.parse() {
            ui.alert(SECTIONS[section], &e);
            return Err(section);
        }
        if self.now.port != self.saved.port {
            if let Err(e) = port(&self.now.port) {
                ui.alert("BitTorrent port", &e);
                return Err(TORRENTS);
            }
        }
        if self.now.private_peers_only && self.now.bridges.iter().zip(&self.saved.bridges).any(|(&on, &was)| on && !was)
        {
            ui.alert("Bridges", "Turn off Private peers only in Peers before enabling a bridge.");
            return Err(PEERS);
        }
        let storage = &self.now.storage;
        self.forget = self
            .usage
            .iter()
            .filter(|u| u.used.is_none() && !storage.iter().any(|d| d.path == u.location.path))
            .map(|u| u.location.path.clone())
            .collect();
        if !self.forget.is_empty() {
            let paths = self.forget.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
            if !ui.confirm("Forget offline storage?", &format!("Nova cannot move objects from {paths}. Reconnect the drive to keep them, or forget it and try to fetch replacements from peers."), "Forget and save") {
                return Err(PRESERVATION);
            }
        }
        Ok(())
    }
}

impl Controller {
    /// Read everything first, so the window opens complete.
    pub(super) fn open_settings(&mut self) {
        if self.configuring.is_some() {
            return;
        }
        let (node, bus) = (self.node.clone(), self.bus.clone());
        let moving = self.moves.moves_storage();
        let read = move || Ok(Outcome::Settings(Box::new(Settings::load(node, bus, moving)?), None));
        self.configuring = Some(self.start_job("Reading settings", "", move |_, _, _| read()));
    }

    pub(super) fn settings(&mut self, ui: &dyn Ui, mut draft: Box<Settings>, error: Option<String>) {
        if let Some(error) = error {
            ui.alert(Action::Settings.label(), &error);
        }
        let section = draft.section;
        let saved = ui.settings(&mut *draft, section);
        self.configuring = None;
        if std::mem::take(&mut draft.keys_changed) {
            self.refresh(true);
        }
        if !saved || draft.now == draft.saved {
            return;
        }
        self.configuring = Some(self.move_storage(move |cancel, moved| match draft.save(cancel, moved) {
            Ok(()) => Outcome::Message("Settings saved".into()),
            Err(error) => Outcome::Settings(draft, Some(error)),
        }));
    }
}
