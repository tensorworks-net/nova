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
pub const SEED: &str = "seed";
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
        id: SEED,
        label: "Keep seeding",
        description: "Seed downloaded torrents for as long as Nova runs, also after a restart. Volunteer copies stay on Nova.",
        default: true,
    }, OptionInfo {
        id: FORWARD,
        label: "Open ports on the router",
        description: "Ask the router over UPnP to let BitTorrent peers connect to this device.",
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

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub estimate_peers: bool,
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
    #[serde(default)]
    pub extensions: BTreeMap<String, ExtensionSettings>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            estimate_peers: true,
            download_folder: None,
            download_alias: String::new(),
            other_download_locations: vec![],
            preservation_locations: vec![],
            bandwidth: Default::default(),
            compression: true,
            new_peer_id_on_start: false,
            private_peers_only: false,
            torrent_port: None,
            extensions: Default::default(),
        }
    }
}

const SETTINGS_FILE: &str = "settings.json";

fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SETTINGS_FILE)
}

pub fn load(data_dir: &Path) -> Result<Settings, String> {
    match fs::read(settings_path(data_dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("settings file is corrupt: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn save(data_dir: &Path, settings: &Settings) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let path = settings_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// Private-only mode disables all external bridges.
pub fn is_enabled(data_dir: &Path, id: &str) -> bool {
    load(data_dir)
        .ok()
        .filter(|s| !s.private_peers_only)
        .and_then(|s| s.extensions.get(id).map(|e| e.enabled))
        .unwrap_or(false)
}

pub fn option(data_dir: &Path, id: &str, option: &str) -> bool {
    let default = info(id).and_then(|e| e.options.iter().find(|o| o.id == option)).map(|o| o.default).unwrap_or(false);
    load(data_dir)
        .ok()
        .and_then(|s| s.extensions.get(id).and_then(|e| e.options.get(option).copied()))
        .unwrap_or(default)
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
    settings.extensions.entry(id.to_string()).or_default().options.insert(option.to_string(), value);
    save(data_dir, &settings)
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ExtensionState {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub enabled: bool,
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
            ExtensionState {
                id: e.id,
                name: e.name,
                description: e.description,
                enabled: !settings.private_peers_only && stored.is_some_and(|s| s.enabled),
                options: e
                    .options
                    .iter()
                    .map(|o| OptionState {
                        id: o.id,
                        label: o.label,
                        description: o.description,
                        value: stored.and_then(|s| s.options.get(o.id).copied()).unwrap_or(o.default),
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
    fn extensions_default_off_and_persist() {
        let dir = std::env::temp_dir().join(format!("nova-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(!is_enabled(&dir, BITTORRENT));
        assert!(option(&dir, BITTORRENT, SEED));
        assert!(load(&dir).unwrap().estimate_peers);
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(settings.estimate_peers);
        save(&dir, &Settings { estimate_peers: false, ..settings }).unwrap();
        set_option(&dir, BITTORRENT, SEED, false).unwrap();
        assert!(!load(&dir).unwrap().estimate_peers);
        assert!(!option(&dir, BITTORRENT, SEED));
        let list = states(&dir).unwrap();
        assert_eq!(list.len(), 8);
        assert!(list.iter().all(|e| !e.enabled));
        assert!(!list[1].enabled);
        assert_eq!(list[0].id, BITTORRENT);
        assert!(!list[0].enabled);
        assert_eq!(list[0].options[0].id, SEED);

        set_enabled(&dir, BITTORRENT, true).unwrap();
        set_option(&dir, BITTORRENT, SEED, true).unwrap();
        assert!(is_enabled(&dir, BITTORRENT));
        assert!(option(&dir, BITTORRENT, SEED));
        assert!(states(&dir).unwrap()[0].options[0].value);
        set_enabled(&dir, BITTORRENT, false).unwrap();
        assert!(!is_enabled(&dir, BITTORRENT));
        assert!(option(&dir, BITTORRENT, SEED), "options survive turning the extension off");

        assert!(set_enabled(&dir, "unknown", true).is_err());
        assert!(set_option(&dir, BITTORRENT, "nope", true).is_err());
        fs::write(dir.join(SETTINGS_FILE), br#"{"extensions":{"ipfs":{"enabled":true}}}"#).unwrap();
        assert_eq!(states(&dir).unwrap().len(), 8);
        assert!(is_enabled(&dir, "ipfs"));
        assert!(!is_enabled(&dir, BITTORRENT));
        fs::write(dir.join(SETTINGS_FILE), b"junk").unwrap();
        assert!(load(&dir).is_err());
    }
}
