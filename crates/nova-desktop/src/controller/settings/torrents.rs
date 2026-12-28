//! Shared by all three native settings windows. Keep the raw edits (including
//! incomplete numbers) when switching pages, and validate the whole draft on Save.
use super::{Field, CONNECTION, SEEDING, TORRENTS};
use crate::controller::Editor;
use nova_core::{ConnectionSettings, PeerProtocol, ProxyType, SeedAction, TorrentSettings};
use std::{collections::BTreeMap, net::IpAddr};
use zeroize::Zeroizing;

pub(super) const DISCOVERY: &str = "Peer discovery…";
pub(super) const QUEUE: &str = "Torrent Queueing…";
pub(super) const FILTER: &str = "IP filtering…";

const ANY: &str = "Any interface";
const ALL: &str = "All addresses";
const NONE: &str = "(None)";
const PROXIES: &[&str] = &[NONE, "SOCKS4", "SOCKS5", "HTTP"];
const PROTOCOLS: &[&str] = &["TCP and µTP", "TCP", "µTP"];
const CONDITIONS: &[&str] = &["any condition", "all conditions"];
const ACTIONS: &[&str] = &["Stop torrent", "Remove torrent", "Remove torrent and delete files", "Enable super seeding"];

#[derive(Clone, PartialEq)]
pub(super) struct Draft {
    original: TorrentSettings,
    values: BTreeMap<&'static str, String>,
    password: Zeroizing<String>,
    interfaces: Vec<String>,
    ips: Vec<String>,
}

fn choices(default: &str, selected: &str, items: impl Iterator<Item = String>) -> Vec<String> {
    let mut list: Vec<_> = items.chain([selected.to_owned()]).filter(|s| s != default).collect();
    list.sort();
    list.dedup();
    list.insert(0, default.to_owned());
    list
}
fn join<T: ToString>(items: &[T]) -> String {
    items.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ")
}

const UPNP: &str = "Use UPnP port forwarding from my router";

impl Draft {
    pub fn new(o: TorrentSettings) -> Self {
        let c = &o.connection;
        let (host, port) = c.endpoint().ok().flatten().unwrap_or(("", 1080));
        let interface = if c.interface.is_empty() { ANY } else { &c.interface };
        let ip = c.bind_ip.map_or_else(|| ALL.into(), |ip| ip.to_string());
        let adapters = ConnectionSettings::interfaces();
        let interfaces = choices(ANY, interface, adapters.iter().map(|p| p.0.clone()));
        let ips = choices(ALL, &ip, adapters.iter().map(|p| p.1.to_string()));
        let kind = match (&c.proxy, c.proxy_type) {
            (None, _) => NONE,
            (_, ProxyType::Socks4) => "SOCKS4",
            (_, ProxyType::Socks5) => "SOCKS5",
            (_, ProxyType::Http) => "HTTP",
        };
        let protocol = match o.protocol {
            PeerProtocol::Both => PROTOCOLS[0],
            PeerProtocol::Tcp => PROTOCOLS[1],
            PeerProtocol::Utp => PROTOCOLS[2],
        };
        let action = match o.seed_action {
            SeedAction::Stop => ACTIONS[0],
            SeedAction::Remove => ACTIONS[1],
            SeedAction::Free => ACTIONS[2],
            SeedAction::SuperSeed => ACTIONS[3],
        };
        let values = BTreeMap::from([
            (UPNP, c.upnp.to_string()),
            ("Type", kind.into()),
            ("Host", host.into()),
            ("Port", port.to_string()),
            ("Perform hostname lookup via proxy", c.proxy_lookup.to_string()),
            ("Authentication", c.proxy_auth.to_string()),
            ("Username", c.proxy_username.clone()),
            ("Network interface", interface.into()),
            ("Optional IP address to bind to", ip),
            ("DNS server for bound connections", c.dns_server.map(|i| i.to_string()).unwrap_or_default()),
            ("Peer connection protocol", protocol.into()),
            ("Global maximum connections", o.max_connections.to_string()),
            ("Maximum connections per torrent", o.connections_per_torrent.to_string()),
            ("Global upload slots", o.upload_slots.to_string()),
            ("Upload slots per torrent", o.slots_per_torrent.to_string()),
            ("Filter path (.dat, .p2p, .p2b)", o.filter_path.clone()),
            ("Manually banned IP addresses", join(&o.banned)),
            ("Apply to trackers", o.filter_trackers.to_string()),
            ("Enable DHT to find more peers", o.dht.to_string()),
            ("Enable Peer Exchange (PeX)", o.pex.to_string()),
            ("Enable Local Peer Discovery", o.local_discovery.to_string()),
            ("Enable anonymous mode", o.anonymous.to_string()),
            ("Maximum active checking torrents", o.max_checking.to_string()),
            ("Torrent Queueing", o.queueing.to_string()),
            ("Maximum active downloads", o.max_downloads.to_string()),
            ("Maximum active uploads", o.max_uploads.to_string()),
            ("Maximum active torrents", o.max_active.to_string()),
            ("Do not count slow torrents in these limits", o.ignore_slow.to_string()),
            ("Download rate threshold (KiB/s)", o.slow_download_kib.to_string()),
            ("Upload rate threshold (KiB/s)", o.slow_upload_kib.to_string()),
            ("Torrent inactivity timer (seconds)", o.slow_seconds.to_string()),
            ("When ratio reaches", o.seed_ratio.to_string()),
            ("Total seeding time (minutes)", o.seed_minutes.to_string()),
            ("Inactive seeding time (minutes)", o.inactive_minutes.to_string()),
            ("When reached", CONDITIONS[o.require_all as usize].into()),
            ("At a seeding limit", action.into()),
            ("Automatically append trackers to new public torrents", o.append_trackers.to_string()),
            ("Append trackers from list URL", o.tracker_list_url.clone()),
            ("Tracker URLs (space-separated)", join(&o.trackers)),
        ]);
        Self { original: o, values, password: Default::default(), interfaces, ips }
    }

    pub fn fields<'a>(&'a self, section: usize, port: &'a str) -> Vec<Field<'a>> {
        let row = |k: &'static str| Field::Row(k, &self.values[k], Editor::Text);
        let check = |k: &'static str| Field::Check(k, self.values[k] == "true");
        let choice = |k: &'static str, items: &[&str]| {
            Field::Row(k, &self.values[k], Editor::Choice(items.iter().map(|s| s.to_string()).collect()))
        };
        match section {
            CONNECTION => vec![
                Field::Heading("Proxy Server"),
                choice("Type", PROXIES),
                row("Host"),
                row("Port"),
                check("Perform hostname lookup via proxy"),
                check("Authentication"),
                row("Username"),
                Field::Row(
                    if self.original.connection.proxy_password.is_empty() {
                        "Password"
                    } else {
                        "Password (blank keeps saved value)"
                    },
                    &self.password,
                    Editor::Password,
                ),
                Field::Heading("Network binding (VPN)"),
                Field::Row(
                    "Network interface",
                    &self.values["Network interface"],
                    Editor::Choice(self.interfaces.clone()),
                ),
                Field::Row(
                    "Optional IP address to bind to",
                    &self.values["Optional IP address to bind to"],
                    Editor::Choice(self.ips.clone()),
                ),
                row("DNS server for bound connections"),
                Field::Heading("Incoming connections"),
                check(UPNP),
            ],
            TORRENTS => vec![
                choice("Peer connection protocol", PROTOCOLS),
                Field::Row("BitTorrent port", port, Editor::Text),
                Field::Buttons(&["Random"]),
                choice("At a seeding limit", ACTIONS),
                Field::Heading("Connection Limits"),
                row("Global maximum connections"),
                row("Maximum connections per torrent"),
                row("Global upload slots"),
                row("Upload slots per torrent"),
                Field::Buttons(&[DISCOVERY, QUEUE, FILTER, "Reload filter"]),
                Field::Heading("Trackers"),
                check("Automatically append trackers to new public torrents"),
                row("Tracker URLs (space-separated)"),
                row("Append trackers from list URL"),
            ],
            SEEDING => vec![
                row("When ratio reaches"),
                row("Total seeding time (minutes)"),
                row("Inactive seeding time (minutes)"),
                choice("When reached", CONDITIONS),
            ],
            _ => unreachable!("unknown torrent settings section"),
        }
    }

    pub fn edit_options(&mut self, ui: &dyn super::Ui, button: &str) {
        let row = |k: &'static str| Field::Row(k, &self.values[k], Editor::Text);
        let check = |k: &'static str| Field::Check(k, self.values[k] == "true");
        let (title, hint, fields) = match button {
            QUEUE => (
                "Torrent Queueing",
                "Use 0 for unlimited. Downloads take priority over seeds.",
                vec![
                    row("Maximum active checking torrents"),
                    check("Torrent Queueing"),
                    row("Maximum active downloads"),
                    row("Maximum active uploads"),
                    row("Maximum active torrents"),
                    check("Do not count slow torrents in these limits"),
                    row("Download rate threshold (KiB/s)"),
                    row("Upload rate threshold (KiB/s)"),
                    row("Torrent inactivity timer (seconds)"),
                ],
            ),
            DISCOVERY => (
                "BitTorrent peer discovery",
                "Private torrents skip public discovery.",
                vec![
                    check("Enable DHT to find more peers"),
                    check("Enable Peer Exchange (PeX)"),
                    check("Enable Local Peer Discovery"),
                    check("Enable anonymous mode"),
                ],
            ),
            FILTER => (
                "BitTorrent IP filtering",
                "Separate IP addresses with spaces.",
                vec![
                    row("Filter path (.dat, .p2p, .p2b)"),
                    row("Manually banned IP addresses"),
                    check("Apply to trackers"),
                ],
            ),
            _ => unreachable!(),
        };
        if let Some(mut values) = ui.form(title, hint, &fields, "Apply") {
            let edits = self.capture(&fields, &mut values);
            self.apply(edits);
        }
    }

    pub fn keep(&mut self, section: usize, values: &mut [String]) {
        // Labels come from the same declaration as the native controls.
        let fields = self.fields(section, "");
        let edits = self.capture(&fields, values);
        self.apply(edits);
    }

    fn capture(&self, fields: &[Field], values: &mut [String]) -> Vec<(Option<&'static str>, String)> {
        let mut edits = vec![];
        for (field, value) in fields.iter().zip(values) {
            match field {
                Field::Row(_, _, Editor::Password) => edits.push((None, std::mem::take(value))),
                Field::Row(label, ..) | Field::Check(label, _) => {
                    if let Some((&key, _)) = self.values.get_key_value(*label) {
                        edits.push((Some(key), value.trim().to_string()));
                    }
                }
                _ => {}
            }
        }
        edits
    }

    fn apply(&mut self, edits: Vec<(Option<&'static str>, String)>) {
        for (key, value) in edits {
            if let Some(key) = key {
                self.values.insert(key, value);
            } else {
                self.password = Zeroizing::new(value);
            }
        }
    }

    pub fn parse(&self) -> Result<TorrentSettings, (usize, String)> {
        let v = |name: &str| self.values[name].as_str();
        let on = |name: &str| v(name) == "true";
        let mut o = self.original.clone();
        let c = &mut o.connection;
        let ip = |s: &str| s.parse::<IpAddr>().map_err(|_| (CONNECTION, "Enter a valid IP address.".into()));
        c.interface = match v("Network interface") {
            ANY => String::new(),
            i => i.into(),
        };
        c.bind_ip = match v("Optional IP address to bind to") {
            ALL => None,
            s => Some(ip(s)?),
        };
        c.dns_server = match v("DNS server for bound connections") {
            "" => None,
            s => Some(ip(s)?),
        };
        c.upnp = on(UPNP);
        c.proxy_lookup = on("Perform hostname lookup via proxy");
        let host = v("Host");
        c.proxy = (v("Type") != NONE).then(|| {
            if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]:{}", v("Port"))
            } else {
                format!("{host}:{}", v("Port"))
            }
        });
        c.proxy_type = match v("Type") {
            "SOCKS4" => ProxyType::Socks4,
            "HTTP" => ProxyType::Http,
            _ => ProxyType::Socks5,
        };
        c.proxy_auth = c.proxy.is_some() && on("Authentication");
        c.proxy_username = if c.proxy_auth { v("Username").into() } else { String::new() };
        c.update_password((!self.password.is_empty()).then(|| self.password.to_string()), &self.original.connection);
        c.validate().map_err(|e| (CONNECTION, e))?;
        o.protocol = match v("Peer connection protocol") {
            "TCP" => PeerProtocol::Tcp,
            "µTP" => PeerProtocol::Utp,
            _ => PeerProtocol::Both,
        };
        macro_rules! number {
            ($page:expr,$name:literal) => {
                v($name).parse().map_err(|_| ($page, format!("Enter a nonnegative number for {}.", $name)))?
            };
        }
        o.max_connections = number!(TORRENTS, "Global maximum connections");
        o.connections_per_torrent = number!(TORRENTS, "Maximum connections per torrent");
        o.upload_slots = number!(TORRENTS, "Global upload slots");
        o.slots_per_torrent = number!(TORRENTS, "Upload slots per torrent");
        o.filter_path = v("Filter path (.dat, .p2p, .p2b)").to_owned();
        o.banned = v("Manually banned IP addresses")
            .split_whitespace()
            .map(|s| s.parse::<IpAddr>().map(|i| i.to_canonical()))
            .collect::<Result<_, _>>()
            .map_err(|_| (TORRENTS, "Separate banned IP addresses with spaces.".to_owned()))?;
        o.filter_trackers = on("Apply to trackers");
        o.dht = on("Enable DHT to find more peers");
        o.pex = on("Enable Peer Exchange (PeX)");
        o.local_discovery = on("Enable Local Peer Discovery");
        o.anonymous = on("Enable anonymous mode");
        o.max_checking = number!(TORRENTS, "Maximum active checking torrents");
        o.queueing = on("Torrent Queueing");
        o.max_downloads = number!(TORRENTS, "Maximum active downloads");
        o.max_uploads = number!(TORRENTS, "Maximum active uploads");
        o.max_active = number!(TORRENTS, "Maximum active torrents");
        o.ignore_slow = on("Do not count slow torrents in these limits");
        o.slow_download_kib = number!(TORRENTS, "Download rate threshold (KiB/s)");
        o.slow_upload_kib = number!(TORRENTS, "Upload rate threshold (KiB/s)");
        o.slow_seconds = number!(TORRENTS, "Torrent inactivity timer (seconds)");
        o.seed_ratio = number!(SEEDING, "When ratio reaches");
        o.seed_minutes = number!(SEEDING, "Total seeding time (minutes)");
        o.inactive_minutes = number!(SEEDING, "Inactive seeding time (minutes)");
        o.require_all = v("When reached") == CONDITIONS[1];
        o.seed_action = match v("At a seeding limit") {
            s if s == ACTIONS[1] => SeedAction::Remove,
            s if s == ACTIONS[2] => SeedAction::Free,
            s if s == ACTIONS[3] => SeedAction::SuperSeed,
            _ => SeedAction::Stop,
        };
        o.append_trackers = on("Automatically append trackers to new public torrents");
        o.tracker_list_url = v("Append trackers from list URL").to_owned();
        o.trackers = v("Tracker URLs (space-separated)").split_whitespace().map(String::from).collect();
        o.validate().map_err(|e| {
            let section = if !o.seed_ratio.is_finite() || o.seed_ratio < 0. { SEEDING } else { TORRENTS };
            (section, e)
        })?;
        Ok(o)
    }
}
