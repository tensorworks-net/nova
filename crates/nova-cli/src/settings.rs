use crate::{password, Switch};
use clap::{Args, ValueEnum};
use nova_core::{ConnectionSettings, PeerProtocol, ProxyType, SeedAction, TorrentSettings};
use std::net::IpAddr;

#[derive(Clone, ValueEnum)]
enum Proxy {
    Socks4,
    Socks5,
    Http,
}

#[derive(Args)]
pub struct ConnectionArgs {
    /// Proxy server for all Nova traffic. Use off to disable.
    #[arg(long, value_name = "HOST:PORT|off")]
    proxy: Option<String>,
    #[arg(long)]
    proxy_type: Option<Proxy>,
    /// Perform hostname lookup via SOCKS5.
    #[arg(long)]
    proxy_lookup: Option<Switch>,
    /// Enable authentication. Turning it off clears saved credentials.
    #[arg(long)]
    proxy_auth: Option<Switch>,
    #[arg(long)]
    proxy_username: Option<String>,
    /// Read a line from stdin. The profile stores the password unencrypted.
    #[arg(long)]
    pub(crate) proxy_password_stdin: bool,
    /// Bind to a network interface by name, or off for any interface.
    #[arg(long)]
    interface: Option<String>,
    /// Optional IP to bind to, or off.
    #[arg(long)]
    bind_ip: Option<String>,
    /// DNS server for a bound connection, or off.
    #[arg(long)]
    dns_server: Option<String>,
}

impl ConnectionArgs {
    pub fn apply(self, c: &mut ConnectionSettings) -> Result<(), String> {
        let before = c.clone();
        if let Some(proxy) = self.proxy {
            c.proxy = (proxy != "off").then_some(proxy);
        }
        if let Some(kind) = self.proxy_type {
            c.proxy_type = match kind {
                Proxy::Socks4 => ProxyType::Socks4,
                Proxy::Socks5 => ProxyType::Socks5,
                Proxy::Http => ProxyType::Http,
            };
        }
        if let Some(on) = self.proxy_lookup {
            c.proxy_lookup = matches!(on, Switch::On)
        }
        if let Some(name) = self.interface {
            c.interface = if name == "off" { String::new() } else { name }
        }
        for (input, field) in [(self.bind_ip, &mut c.bind_ip), (self.dns_server, &mut c.dns_server)] {
            if let Some(s) = input {
                *field = if s == "off" { None } else { Some(s.parse().map_err(|_| "Use an IP address or off.")?) }
            }
        }
        let credentials = self.proxy_username.is_some() || self.proxy_password_stdin;
        if credentials && matches!(self.proxy_auth, Some(Switch::Off)) {
            return Err("Omit credentials when disabling proxy authentication.".into());
        }
        if let Some(username) = self.proxy_username {
            c.proxy_username = username;
        }
        if let Some(on) = self.proxy_auth {
            c.proxy_auth = matches!(on, Switch::On)
        } else if credentials {
            c.proxy_auth = true
        }
        if c.proxy.is_none() {
            if credentials || matches!(self.proxy_auth, Some(Switch::On)) {
                return Err("Choose a proxy server first.".into());
            }
            c.proxy_auth = false;
        }
        if !c.proxy_auth {
            c.proxy_username.clear()
        }
        let pass = if self.proxy_password_stdin { Some(password(true, false)?.to_string()) } else { None };
        c.update_password(pass, &before);
        c.validate()
    }
}

#[derive(Clone, ValueEnum)]
enum Protocol {
    Both,
    Tcp,
    Utp,
}
#[derive(Clone, ValueEnum)]
enum Action {
    Stop,
    Remove,
    Free,
    SuperSeed,
}

#[derive(Args)]
pub struct TorrentArgs {
    /// TCP and µTP (both), TCP, or µTP. A proxy requires TCP.
    #[arg(long)]
    protocol: Option<Protocol>,
    /// Stop, remove, free Nova's seed data, or switch to super seeding.
    #[arg(long)]
    seed_action: Option<Action>,
    /// Replace the list of additional public trackers. Repeat for more, or use off to clear.
    #[arg(long)]
    tracker: Vec<String>,
    /// Add public trackers from a text list at an HTTP(S) URL. Use off to clear.
    #[arg(long)]
    tracker_list_url: Option<String>,
    /// Replace the IP ban list. Repeat for more, or use off to clear.
    #[arg(long)]
    ban: Vec<String>,
    /// IP filter file (.dat, .p2p, .p2b), or off.
    #[arg(long)]
    filter_path: Option<String>,
    #[arg(long)]
    max_connections: Option<usize>,
    #[arg(long)]
    connections_per_torrent: Option<usize>,
    #[arg(long)]
    upload_slots: Option<usize>,
    #[arg(long)]
    slots_per_torrent: Option<usize>,
    #[arg(long)]
    dht: Option<Switch>,
    #[arg(long)]
    pex: Option<Switch>,
    #[arg(long)]
    local_discovery: Option<Switch>,
    #[arg(long)]
    anonymous: Option<Switch>,
    #[arg(long)]
    queueing: Option<Switch>,
    #[arg(long)]
    max_checking: Option<usize>,
    #[arg(long)]
    max_downloads: Option<usize>,
    #[arg(long)]
    max_uploads: Option<usize>,
    #[arg(long)]
    max_active: Option<usize>,
    #[arg(long)]
    ignore_slow: Option<Switch>,
    #[arg(long)]
    slow_download_kib: Option<u32>,
    #[arg(long)]
    slow_upload_kib: Option<u32>,
    #[arg(long)]
    slow_seconds: Option<u32>,
    /// Set the profile-wide inactivity limit. Zero clears it.
    #[arg(long)]
    inactive_minutes: Option<u32>,
    /// Require every enabled seeding limit across Nova.
    #[arg(long)]
    require_all: Option<Switch>,
    #[arg(long)]
    append_trackers: Option<Switch>,
    #[arg(long)]
    filter_trackers: Option<Switch>,
}
impl TorrentArgs {
    pub fn apply(self, o: &mut TorrentSettings) -> Result<(), String> {
        if let Some(protocol) = self.protocol {
            o.protocol = match protocol {
                Protocol::Both => PeerProtocol::Both,
                Protocol::Tcp => PeerProtocol::Tcp,
                Protocol::Utp => PeerProtocol::Utp,
            }
        }
        if let Some(action) = self.seed_action {
            o.seed_action = match action {
                Action::Stop => SeedAction::Stop,
                Action::Remove => SeedAction::Remove,
                Action::Free => SeedAction::Free,
                Action::SuperSeed => SeedAction::SuperSeed,
            }
        }
        if let Some(url) = self.tracker_list_url {
            o.tracker_list_url = if url == "off" { String::new() } else { url };
            o.tracker_list.clear();
        }
        if !self.tracker.is_empty() {
            o.trackers = if self.tracker == ["off"] { vec![] } else { self.tracker };
        }
        if let Some(path) = self.filter_path {
            o.filter_path = if path == "off" {
                String::new()
            } else {
                std::fs::canonicalize(path).map_err(|e| e.to_string())?.to_string_lossy().into_owned()
            };
        }
        if !self.ban.is_empty() {
            o.banned = if self.ban == ["off"] {
                vec![]
            } else {
                self.ban
                    .iter()
                    .map(|s| s.parse::<IpAddr>().map(|ip| ip.to_canonical()))
                    .collect::<Result<_, _>>()
                    .map_err(|_| "Use an IP address or off.")?
            };
        }
        if let Some(v) = self.max_connections {
            o.max_connections = v;
        }
        if let Some(v) = self.connections_per_torrent {
            o.connections_per_torrent = v;
        }
        if let Some(v) = self.upload_slots {
            o.upload_slots = v;
        }
        if let Some(v) = self.slots_per_torrent {
            o.slots_per_torrent = v;
        }
        if let Some(v) = self.dht {
            o.dht = matches!(v, Switch::On);
        }
        if let Some(v) = self.pex {
            o.pex = matches!(v, Switch::On);
        }
        if let Some(v) = self.local_discovery {
            o.local_discovery = matches!(v, Switch::On);
        }
        if let Some(v) = self.anonymous {
            o.anonymous = matches!(v, Switch::On);
        }
        if let Some(v) = self.queueing {
            o.queueing = matches!(v, Switch::On);
        }
        if let Some(v) = self.max_checking {
            o.max_checking = v;
        }
        if let Some(v) = self.max_downloads {
            o.max_downloads = v;
        }
        if let Some(v) = self.max_uploads {
            o.max_uploads = v;
        }
        if let Some(v) = self.max_active {
            o.max_active = v;
        }
        if let Some(v) = self.ignore_slow {
            o.ignore_slow = matches!(v, Switch::On);
        }
        if let Some(v) = self.slow_download_kib {
            o.slow_download_kib = v;
        }
        if let Some(v) = self.slow_upload_kib {
            o.slow_upload_kib = v;
        }
        if let Some(v) = self.slow_seconds {
            o.slow_seconds = v;
        }
        if let Some(v) = self.inactive_minutes {
            o.inactive_minutes = v;
        }
        if let Some(v) = self.require_all {
            o.require_all = matches!(v, Switch::On);
        }
        if let Some(v) = self.append_trackers {
            o.append_trackers = matches!(v, Switch::On);
        }
        if let Some(v) = self.filter_trackers {
            o.filter_trackers = matches!(v, Switch::On);
        }
        Ok(())
    }
}
