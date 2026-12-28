//! Local policy used by the session, piece client, magnet resolver and seeder.
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerProtocol {
    #[default]
    Both,
    Tcp,
    Utp,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SeedAction {
    #[default]
    Stop,
    Remove,
    Free,
    SuperSeed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentSettings {
    pub seed_ratio: f64,
    pub seed_minutes: u32,
    pub inactive_minutes: u32,
    pub require_all: bool,
    pub seed_action: SeedAction,
    #[serde(skip)]
    pub connection: crate::ConnectionSettings,
    #[serde(rename = "proxy", skip_serializing)]
    pub legacy_proxy: Option<String>,
    pub protocol: PeerProtocol,
    pub max_connections: usize,
    pub connections_per_torrent: usize,
    pub upload_slots: usize,
    pub slots_per_torrent: usize,
    pub dht: bool,
    pub pex: bool,
    pub local_discovery: bool,
    pub anonymous: bool,
    pub queueing: bool,
    pub max_downloads: usize,
    pub max_uploads: usize,
    pub max_active: usize,
    pub max_checking: usize,
    pub ignore_slow: bool,
    pub slow_download_kib: u32,
    pub slow_upload_kib: u32,
    pub slow_seconds: u32,
    pub append_trackers: bool,
    pub trackers: Vec<String>,
    /// A separate list downloaded through the selected route and cached in this profile.
    pub tracker_list_url: String,
    pub tracker_list: Vec<String>,
    pub banned: Vec<IpAddr>,
    pub filter_trackers: bool,
    pub filter_path: String,
    #[serde(skip)]
    pub ranges: std::sync::Arc<Vec<(IpAddr, IpAddr)>>,
}

impl Default for TorrentSettings {
    fn default() -> Self {
        Self {
            seed_ratio: 0.,
            seed_minutes: 0,
            inactive_minutes: 0,
            require_all: false,
            seed_action: SeedAction::Stop,
            connection: Default::default(),
            legacy_proxy: None,
            protocol: PeerProtocol::Both,
            max_connections: 500,
            connections_per_torrent: 100,
            upload_slots: 20,
            slots_per_torrent: 4,
            dht: true,
            pex: true,
            local_discovery: true,
            anonymous: false,
            queueing: false,
            max_downloads: 3,
            max_uploads: 3,
            max_active: 5,
            max_checking: 1,
            ignore_slow: false,
            slow_download_kib: 2,
            slow_upload_kib: 2,
            slow_seconds: 60,
            append_trackers: false,
            trackers: vec![],
            tracker_list_url: String::new(),
            tracker_list: vec![],
            banned: vec![],
            filter_trackers: false,
            filter_path: String::new(),
            ranges: Default::default(),
        }
    }
}

impl TorrentSettings {
    pub fn validate(&self) -> Result<(), String> {
        self.seeding_limits().validate()?;
        self.connection.validate()?;
        if self.proxied() && self.protocol == PeerProtocol::Utp {
            return Err("Use TCP or TCP and µTP with a proxy.".into());
        }
        if [
            self.max_connections,
            self.connections_per_torrent,
            self.upload_slots,
            self.slots_per_torrent,
            self.max_downloads,
            self.max_uploads,
            self.max_active,
            self.max_checking,
        ]
        .into_iter()
        .any(|n| n > 65535)
        {
            return Err("Enter a limit from 1 to 65535, or 0 for unlimited.".into());
        }
        if self.ignore_slow && self.slow_seconds == 0 {
            return Err("Enter an inactivity timer of at least one second.".into());
        }
        if !self.tracker_list_url.is_empty()
            && (self.tracker_list_url.len() > 2048 || super::swarm::proxy_tracker(&self.tracker_list_url).is_none())
        {
            return Err("Use a public HTTP or HTTPS tracker list URL.".into());
        }
        if self.trackers.len() > 64
            || self.tracker_list.len() > 64
            || self.trackers.iter().chain(&self.tracker_list).any(|t| {
                t.len() > 512
                    || !url::Url::parse(t).is_ok_and(|u| {
                        matches!(u.scheme(), "http" | "https" | "udp")
                            && u.has_host()
                            && u.port_or_known_default().is_some_and(|p| p != 0)
                            && u.username().is_empty()
                            && u.password().is_none()
                            && u.fragment().is_none()
                    })
            })
        {
            return Err("Use up to 64 HTTP, HTTPS or UDP tracker URLs, separated by spaces.".into());
        }
        Ok(())
    }

    pub(super) fn refresh_tracker_list(&mut self) -> Result<(), String> {
        use std::io::Read;
        let client = self
            .connection
            .http_blocking(
                reqwest::blocking::Client::builder()
                    .timeout(std::time::Duration::from_secs(15))
                    .redirect(reqwest::redirect::Policy::none()),
            )?
            .build()
            .map_err(crate::protocol::err)?;
        let response = client.get(&self.tracker_list_url).send().map_err(|e| e.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!("Tracker list returned HTTP {}.", response.status().as_u16()));
        }
        let mut text = String::new();
        response.take(262145).read_to_string(&mut text).map_err(crate::protocol::err)?;
        if text.len() > 262144 {
            return Err("Tracker list exceeds 256 KiB.".into());
        }
        self.tracker_list = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .take(64)
            .map(String::from)
            .collect();
        if self.tracker_list.is_empty() {
            return Err("The tracker list is empty.".into());
        }
        self.validate()
    }

    pub(super) fn proxied(&self) -> bool {
        self.connection.proxy.is_some()
    }
    pub fn load_filter(&mut self, force: bool) -> Result<(), String> {
        self.ranges = if self.filter_path.is_empty() {
            Default::default()
        } else {
            super::filter::load(self.filter_path.as_ref(), force)?
        };
        Ok(())
    }
    pub(super) fn blocked(&self, addr: SocketAddr) -> bool {
        let ip = addr.ip().to_canonical();
        let i = self.ranges.partition_point(|r| r.0 <= ip);
        (i > 0 && ip <= self.ranges[i - 1].1) || self.banned.contains(&ip)
    }
    pub(super) fn peer_id(&self) -> [u8; 20] {
        if self.anonymous {
            rand::random()
        } else {
            super::peer_id()
        }
    }
    pub(super) fn trackers_for(&self, mut trackers: Vec<String>, private: bool) -> Vec<String> {
        if !private {
            let manual = self.trackers.iter().filter(|_| self.append_trackers);
            let fetched = self.tracker_list.iter().filter(|_| !self.tracker_list_url.is_empty());
            for t in manual.chain(fetched) {
                if trackers.len() < 64 && !trackers.contains(t) {
                    trackers.push(t.clone())
                }
            }
        }
        trackers
    }
    pub(super) fn reached(&self, size: u64, uploaded: u64, millis: u64, idle: u64) -> bool {
        self.seeding_limits().reached(size, uploaded, millis, idle)
    }
    pub(super) fn remaining(&self, millis: u64, idle: u64) -> Option<u64> {
        let timers = [(self.seed_minutes, millis), (self.inactive_minutes, idle)];
        let remaining = timers
            .into_iter()
            .filter(|(minutes, _)| *minutes != 0)
            .map(|(minutes, used)| (u64::from(minutes) * 60000).saturating_sub(used).div_ceil(1000));
        if self.require_all {
            remaining.max().filter(|n| *n != 0)
        } else {
            remaining.min()
        }
    }
}

pub(super) fn cap(n: usize) -> usize {
    if n == 0 {
        65535
    } else {
        n
    }
}

#[test]
fn limits_work_independently_or_together_and_never_append_to_private_swarms() {
    let mut o = TorrentSettings {
        seed_ratio: 1.5,
        seed_minutes: 5,
        inactive_minutes: 1,
        append_trackers: true,
        trackers: vec!["https://tracker.invalid".into()],
        ..Default::default()
    };
    assert!(o.reached(10, 0, 60000, 60000));
    assert!(!o.reached(10, 14, 299999, 59000));
    assert_eq!(o.remaining(299000, 30000), Some(1));
    o.require_all = true;
    assert!(!o.reached(10, 15, 300000, 0));
    assert_eq!(o.remaining(299000, 30000), Some(30));
    assert!(o.reached(10, 15, 300000, 60000));
    assert!(o.trackers_for(vec![], true).is_empty());
    assert_eq!(o.trackers_for(o.trackers.clone(), false), o.trackers);
    o.inactive_minutes = 0;
    assert!(o.reached(10, 15, 300000, 0));
    o.seed_ratio = 0.;
    o.seed_minutes = 0;
    assert!(!o.reached(10, 15, 300000, 60000));
}
