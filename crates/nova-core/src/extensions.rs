use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DownloadLocation {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alias: String,
}

impl DownloadLocation {
    pub fn label(&self) -> String {
        if self.alias.trim().is_empty() {
            self.path.display().to_string()
        } else {
            self.alias.trim().to_owned()
        }
    }
}

pub const BITTORRENT: &str = "bittorrent";
pub const USENET: &str = "usenet";
pub const FORWARD: &str = "forward";

pub struct OptionInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub default: bool,
}

pub struct ExtensionInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub options: &'static [OptionInfo],
}

pub const EXTENSIONS: &[ExtensionInfo] = &[ExtensionInfo {
    id: BITTORRENT,
    name: "BitTorrent bridge",
    description: "Import v1, hybrid and v2 torrents and fetch missing pieces during downloads and preservation. \
                  This can contact trackers, the DHT and BitTorrent peers. \
                  Switch off to stop contact with BitTorrent peers.",
    options: &[OptionInfo {
        id: FORWARD,
        label: "Open ports on the router",
        description: "Use UPnP for Nova and enabled bridges. This is the shared connection setting.",
        default: true,
    }],
}, ExtensionInfo {
    id: USENET,
    name: "Usenet bridge",
    description: "Import verified files and retrieve missing content over TLS from your configured Usenet server. Downloads can consume your provider allowance and disclose article IDs.",
    options: &[],
},
    exact("ed2k", "eMule / Kad", "Queue an exact ED2K hash with local aMule. Its own sharing and queue settings apply."),
    exact("ipfs", "IPFS", "Read a file CID through local Kubo. Its own network settings apply."),
    exact("dc", "Direct Connect", "Queue a Tiger Tree Hash with local AirDC++. Its own sharing and queue settings apply."),
    exact("http", "HTTP / HTTPS", "Download verified mirrors from public web servers. Servers see your IP address."),
    exact("soulseek", "Soulseek", "Queue an exact username and file path with local slskd. Its own sharing and queue settings apply."),
    exact("gnutella2", "Gnutella2", "Retrieve a SHA-1 URN from configured source peers."),
];
const fn exact(id: &'static str, name: &'static str, description: &'static str) -> ExtensionInfo {
    ExtensionInfo { id, name, description, options: &[] }
}

pub fn info(id: &str) -> Option<&'static ExtensionInfo> {
    EXTENSIONS.iter().find(|e| e.id == id)
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct ExtensionSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub options: BTreeMap<String, bool>,
}

/// Services offered to other public libp2p peers. Nova's own DCUtR stays enabled.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct PeerAssistance {
    pub autonat: bool,
    pub relay: bool,
    pub max_circuits: u16,
    pub circuit_kib: u16,
}

impl Default for PeerAssistance {
    fn default() -> Self {
        Self { autonat: false, relay: false, max_circuits: 4, circuit_kib: 128 }
    }
}

impl PeerAssistance {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=16).contains(&self.max_circuits) {
            return Err("Choose 1 to 16 simultaneous relay connections.".into());
        }
        if !(64..=4096).contains(&self.circuit_kib) {
            return Err("Choose 64 to 4096 KiB per relay connection.".into());
        }
        Ok(())
    }
}

impl crate::Nova {
    pub fn peer_assistance(&self) -> Result<PeerAssistance, String> {
        Ok(load(&self.profile)?.peer_assistance)
    }

    pub fn set_peer_assistance(&self, options: PeerAssistance) -> Result<(), String> {
        options.validate()?;
        let _lock = crate::write_lock(&self.profile)?;
        let mut settings = load(&self.profile)?;
        settings.peer_assistance = options;
        save(&self.profile, &settings)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub estimate_peers: bool,
    pub peer_assistance: PeerAssistance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_folder: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_alias: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_download_locations: Vec<DownloadLocation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) preservation_locations: Vec<crate::replication::Store>,
    #[serde(default)]
    pub bandwidth: crate::Bandwidth,
    /// Exchange and preserve data compressed where that helps.
    pub compression: bool,
    #[serde(default)]
    pub new_peer_id_on_start: bool,
    #[serde(default)]
    pub private_peers_only: bool,
    /// Where BitTorrent peers connect. The next port is used too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_port: Option<u16>,
    pub torrent: crate::TorrentSettings,
    pub connection: crate::ConnectionSettings,
    #[serde(skip_serializing_if = "crate::ProxyPassword::is_empty")]
    pub(crate) proxy_password: crate::ProxyPassword,
    #[serde(default)]
    pub extensions: BTreeMap<String, ExtensionSettings>,
}

fn bittorrent_defaults() -> ExtensionSettings {
    ExtensionSettings { enabled: true, ..Default::default() }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            estimate_peers: true,
            peer_assistance: Default::default(),
            download_folder: None,
            download_alias: String::new(),
            other_download_locations: vec![],
            preservation_locations: vec![],
            bandwidth: Default::default(),
            compression: true,
            new_peer_id_on_start: false,
            private_peers_only: false,
            torrent_port: None,
            torrent: Default::default(),
            connection: Default::default(),
            proxy_password: Default::default(),
            extensions: BTreeMap::from([(BITTORRENT.to_owned(), bittorrent_defaults())]),
        }
    }
}

const SETTINGS_FILE: &str = "settings.json";

fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SETTINGS_FILE)
}

pub fn load(data_dir: &Path) -> Result<Settings, String> {
    match fs::read(settings_path(data_dir)) {
        Ok(bytes) => {
            #[derive(Deserialize)]
            struct Profile {
                seeding_limits: Option<crate::SeedingLimits>,
                #[serde(flatten)]
                settings: Settings,
            }
            let Profile { mut settings, seeding_limits } =
                serde_json::from_slice(&bytes).map_err(|e| format!("settings file is corrupt: {e}"))?;
            // Old profiles have the thresholds under torrent. The new section takes precedence.
            if let Some(limits) = seeding_limits {
                limits.apply(&mut settings.torrent);
            }
            if let Some(old) = settings.torrent.legacy_proxy.take() {
                settings.connection.proxy.get_or_insert(old);
            }
            // BitTorrent seeding follows the bridge and the profile limits. Drop the old global switch on the next save.
            {
                let bridge = settings.extensions.entry(BITTORRENT.to_owned()).or_insert_with(bittorrent_defaults);
                bridge.options.remove("seed");
                // Before UPnP was shared, only the BitTorrent option existed.
                if let Some(old) = bridge.options.remove(FORWARD) {
                    settings.connection.upnp = old;
                }
            }
            settings.connection.proxy_password = settings.proxy_password.clone();
            settings.torrent.connection = settings.connection.clone();
            Ok(settings)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn save(data_dir: &Path, settings: &Settings) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let path = settings_path(data_dir);
    // A proxy password, if supplied, is local to this profile. Create with owner-only permissions on Unix.
    let mut tmp = tempfile::NamedTempFile::new_in(data_dir).map_err(|e| e.to_string())?;
    // Keep the public torrent API compatible while storing each threshold only once.
    let mut profile = serde_json::to_value(settings).map_err(crate::protocol::err)?;
    let limits = serde_json::to_value(settings.torrent.seeding_limits()).map_err(crate::protocol::err)?;
    if let (Some(torrent), Some(shared)) = (profile["torrent"].as_object_mut(), limits.as_object()) {
        for field in shared.keys() {
            torrent.remove(field);
        }
    }
    profile["seeding_limits"] = limits;
    serde_json::to_writer_pretty(tmp.as_file_mut(), &profile).map_err(|e| e.to_string())?;
    tmp.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Private-only mode disables all external bridges.
pub fn is_enabled(data_dir: &Path, id: &str) -> bool {
    load(data_dir)
        .ok()
        .filter(|s| !s.private_peers_only)
        .and_then(|s| s.extensions.get(id).map(|e| e.enabled))
        .unwrap_or(false)
}

pub fn set_enabled(data_dir: &Path, id: &str, enabled: bool) -> Result<(), String> {
    info(id).ok_or_else(|| format!("unknown extension {id:?}"))?;
    let mut settings = load(data_dir)?;
    if enabled && settings.private_peers_only {
        return Err("Turn off “Private peers only” first. Bridges contact peers without your peering keys.".into());
    }
    settings.extensions.entry(id.to_string()).or_default().enabled = enabled;
    save(data_dir, &settings)
}

pub fn set_option(data_dir: &Path, id: &str, option: &str, value: bool) -> Result<(), String> {
    let ext = info(id).ok_or_else(|| format!("unknown extension {id:?}"))?;
    if !ext.options.iter().any(|o| o.id == option) {
        return Err(format!("extension {id:?} has no option {option:?}"));
    }
    let mut settings = load(data_dir)?;
    if id == BITTORRENT && option == FORWARD {
        settings.connection.upnp = value;
    } else {
        settings.extensions.entry(id.to_string()).or_default().options.insert(option.to_string(), value);
    }
    save(data_dir, &settings)
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ExtensionState {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// Whether the bridge can be used now, including the private peer restriction.
    pub enabled: bool,
    /// Saved checkbox value, even while private mode suspends the bridge.
    #[serde(skip)]
    pub configured: bool,
    pub options: Vec<OptionState>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct OptionState {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub value: bool,
}

pub fn states(data_dir: &Path) -> Result<Vec<ExtensionState>, String> {
    let settings = load(data_dir)?;
    Ok(EXTENSIONS
        .iter()
        .map(|e| {
            let stored = settings.extensions.get(e.id);
            let configured = stored.is_some_and(|s| s.enabled);
            ExtensionState {
                id: e.id,
                name: e.name,
                description: e.description,
                enabled: !settings.private_peers_only && configured,
                configured,
                options: e
                    .options
                    .iter()
                    .map(|o| OptionState {
                        id: o.id,
                        label: o.label,
                        description: o.description,
                        value: if e.id == BITTORRENT && o.id == FORWARD {
                            settings.connection.upnp
                        } else {
                            stored.and_then(|s| s.options.get(o.id).copied()).unwrap_or(o.default)
                        },
                    })
                    .collect(),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bittorrent_defaults_on_and_explicit_settings_persist() {
        let dir = std::env::temp_dir().join(format!("nova-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(is_enabled(&dir, BITTORRENT));
        assert!(load(&dir).unwrap().connection.upnp);
        assert!(load(&dir).unwrap().estimate_peers);
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(settings.estimate_peers);
        save(&dir, &Settings { estimate_peers: false, ..settings }).unwrap();
        set_option(&dir, BITTORRENT, FORWARD, false).unwrap();
        assert!(!load(&dir).unwrap().estimate_peers);
        assert!(!load(&dir).unwrap().connection.upnp);
        let list = states(&dir).unwrap();
        assert_eq!(list.len(), 8);
        assert!(list[1..].iter().all(|e| !e.enabled));
        assert!(!list[1].enabled);
        assert_eq!(list[0].id, BITTORRENT);
        assert!(list[0].enabled);
        assert_eq!(list[0].options[0].id, FORWARD);

        set_enabled(&dir, BITTORRENT, true).unwrap();
        set_option(&dir, BITTORRENT, FORWARD, true).unwrap();
        assert!(is_enabled(&dir, BITTORRENT));
        assert!(load(&dir).unwrap().connection.upnp);
        assert!(states(&dir).unwrap()[0].options[0].value);
        set_enabled(&dir, BITTORRENT, false).unwrap();
        assert!(!is_enabled(&dir, BITTORRENT));
        assert!(load(&dir).unwrap().connection.upnp, "options survive turning the extension off");

        assert!(set_enabled(&dir, "unknown", true).is_err());
        assert!(set_option(&dir, BITTORRENT, "nope", true).is_err());
        assert!(set_option(&dir, BITTORRENT, "seed", false).is_err());
        fs::write(
            dir.join(SETTINGS_FILE),
            br#"{"extensions":{"bittorrent":{"enabled":true,"options":{"seed":false,"forward":false}}}}"#,
        )
        .unwrap();
        let legacy = load(&dir).unwrap();
        assert!(legacy.extensions[BITTORRENT].options.is_empty());
        assert!(!legacy.connection.upnp);
        save(&dir, &legacy).unwrap();
        assert!(!load(&dir).unwrap().connection.upnp);
        let torrent = &states(&dir).unwrap()[0];
        assert!(torrent.enabled && torrent.options.len() == 1 && !torrent.options[0].value);
        fs::write(dir.join(SETTINGS_FILE), br#"{"extensions":{"ipfs":{"enabled":true}}}"#).unwrap();
        assert_eq!(states(&dir).unwrap().len(), 8);
        assert!(is_enabled(&dir, "ipfs"));
        assert!(is_enabled(&dir, BITTORRENT));
        fs::write(dir.join(SETTINGS_FILE), b"junk").unwrap();
        assert!(load(&dir).is_err());
    }
}
