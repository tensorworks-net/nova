mod daemon;
mod service;
mod settings;
use clap::{Parser, Subcommand, ValueEnum};
use nova_core::{
    query::bytes, replication::Policy, FetchOutcome, IndexKeys as KeySet, KeyBackup, KeyLock, Nova, Protection,
    SearchMode, Secret, BITTORRENT, FORWARD,
};
use serde_json::{json, Value};
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// How much longer to wait for the first peers when they answer slowly.
const MEETING: Duration = Duration::from_secs(8);

/// Manage Nova indexes. JSON goes to stdout, progress to stderr.
#[derive(Parser)]
#[command(name = "nova", bin_name = "nova", version)]
struct Args {
    /// Override NOVA_DATA_DIR.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Use the running service for this profile.
    #[arg(long, global = true, conflicts_with = "master_key_file")]
    remote: bool,
    /// Load a private 32-byte credential instead of the desktop keystore.
    #[arg(long, global = true)]
    master_key_file: Option<PathBuf>,
    #[cfg(windows)]
    #[arg(long, hide = true)]
    windows_service: bool,
    /// Seconds to wait for peer announcements.
    #[arg(long, global = true, default_value_t = 3)]
    wait: u64,
    /// Trusted UDP seed (IPv4:port). Repeat up to eight times.
    #[arg(long, global = true)]
    bootstrap: Vec<std::net::SocketAddrV4>,
    /// Introduce peers on this UDP port.
    #[arg(long, global = true, value_parser=clap::value_parser!(u16).range(1..))]
    seed_port: Option<u16>,
    /// Disable LAN broadcasts and multicast.
    #[arg(long, global = true)]
    no_lan: bool,
    /// Disable public libp2p discovery and NAT traversal.
    #[arg(long, global = true)]
    no_internet: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new random service credential. Never overwrites a file.
    InitServiceKey { file: PathBuf },
    /// Install or remove the native boot service as administrator.
    Service {
        #[command(subcommand)]
        action: service::Action,
    },
    /// Check the running service and its workers.
    Health,
    /// Shut down a running service.
    Stop,
    /// Manage persistent downloads. Use --remote download to enqueue.
    Queue {
        #[command(subcommand)]
        action: Option<daemon::QueueAction>,
    },
    /// Serve files, maintain subscriptions and resume queued downloads.
    Serve,
    /// List peers and round-trip times.
    Peers {
        /// Enable or disable peer count estimates.
        #[arg(long, value_name = "on|off")]
        estimate: Option<Switch>,
        /// Answer public libp2p reachability checks.
        #[arg(long, value_name = "on|off")]
        autonat: Option<Switch>,
        /// Forward public libp2p traffic for up to 30 seconds per circuit.
        #[arg(long, value_name = "on|off")]
        relay: Option<Switch>,
        /// Maximum simultaneous relay circuits (1-16).
        #[arg(long)]
        relay_connections: Option<u16>,
        /// Data budget per relay circuit in KiB (64-4096).
        #[arg(long)]
        relay_kib: Option<u16>,
    },
    /// Manage the peer ID offline.
    PeerId {
        /// Replace the peer key, keeping signing keys intact.
        #[arg(long, conflicts_with = "on_start")]
        generate: bool,
        /// Rotate the peer ID on network startup.
        #[arg(long, value_name = "on|off")]
        on_start: Option<Switch>,
    },
    /// List signing, peering and encryption keys, or move them between devices.
    Keys {
        #[command(subcommand)]
        action: Option<KeysAction>,
    },
    /// Create a signing key, protected by the system keystore.
    Keygen {
        name: String,
        /// Protect the key with a passphrase instead.
        #[arg(long)]
        passphrase: bool,
        #[arg(long)]
        passphrase_stdin: bool,
        /// Ask with Windows Hello or Touch ID before each publish.
        #[arg(long, conflicts_with_all = ["passphrase", "passphrase_stdin"])]
        ask: bool,
        /// Without a keystore, store the key unencrypted.
        #[arg(long, conflicts_with_all = ["passphrase", "passphrase_stdin", "ask"])]
        unprotected: bool,
    },
    /// List owned and followed indexes.
    Indexes,
    /// Create an index with permanent key settings.
    Create {
        name: String,
        /// Generate a peering key to restrict access.
        #[arg(long, conflicts_with = "peering_key_file")]
        private: bool,
        /// Generate a key to encrypt file names, fields and contents.
        #[arg(long, conflicts_with = "encryption_key_file")]
        encrypted: bool,
        /// Reuse a group's peering key.
        #[arg(long, value_name = "FILE")]
        peering_key_file: Option<PathBuf>,
        /// Read an existing encryption key from a file.
        #[arg(long, value_name = "FILE")]
        encryption_key_file: Option<PathBuf>,
    },
    /// Print a secret invite for the current version.
    Invite {
        index: String,
        /// Omit the encryption key.
        #[arg(long)]
        storage_only: bool,
    },
    /// Print keys for backup. Lost encryption keys are unrecoverable.
    IndexKeys { index: String },
    /// Rename a local index.
    Rename { index: String, name: String },
    /// Delete a local index. Published data remains available.
    Delete { index: String },
    /// Import files and optional JSON metadata. A directory becomes one folder.
    Add {
        index: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[arg(long, default_value = "{}")]
        fields: String,
    },
    /// Create a v1 .torrent file from a file or folder, without overwriting anything.
    CreateTorrent {
        data: PathBuf,
        output: PathBuf,
        /// Tracker URL to include. Repeat to add more.
        #[arg(long)]
        tracker: Vec<String>,
        /// Restrict discovery to the torrent's tracker.
        #[arg(long)]
        private: bool,
        /// Also add to this index and verify the data for seeding.
        #[arg(long, value_name = "INDEX")]
        seed: Option<String>,
    },
    /// Add a .torrent file to an index and verify a local file or folder for seeding.
    SeedTorrent { index: String, torrent: PathBuf, data: PathBuf },
    /// Show live BitTorrent peers, trackers, ratio and time left for an index entry.
    TorrentStatus { index: String, file: u64 },
    /// Import v1, hybrid or v2 torrents with the bridge enabled.
    Import {
        index: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[arg(long, default_value = "{}")]
        fields: String,
    },
    /// List other public indexes as entries of this one, so its readers can follow them.
    AddIndex {
        index: String,
        /// Local ID, index ID or current version of an index that you published or follow.
        #[arg(required = true)]
        indexes: Vec<String>,
        #[arg(long, default_value = "{}")]
        fields: String,
    },
    /// Add an entry of another public index to one of your own, without downloading it.
    AddFrom {
        index: String,
        /// The index that has the entry.
        source: String,
        file: u64,
        /// Only this file or subfolder of a folder.
        #[arg(long)]
        path: Option<String>,
    },
    /// List the files in a folder.
    Files { index: String, file: u64 },
    /// Replace the JSON metadata of a file or folder.
    Fields { index: String, file: u64, fields: String },
    /// Export a signed index graph as expanded JSON-LD.
    Jsonld { index: String },
    /// Output the JSON-LD context for compact entry fields.
    Context { index: String },
    /// Export a SHACL Core shape in JSON-LD.
    Shapes { index: String },
    /// List references and backlinks in the local library.
    Related { index: String, file: u64 },
    /// Read a signed entry by permanent or version URL in a published or followed index.
    Resolve { url: String },
    /// Query local published graphs with SPARQL. No remote services.
    Sparql {
        query: String,
        #[arg(long)]
        index: Option<String>,
    },
    /// View or set field types, semantic properties and minimum tree depth.
    Configure {
        index: String,
        #[arg(long)]
        schema: Option<String>,
        /// JSON object with class, properties, and assertions about this index.
        #[arg(long)]
        semantics: Option<String>,
        /// Inline JSON-LD context with property and datatype mappings.
        #[arg(long)]
        context: Option<String>,
        /// Import a published public index's schema and vocabulary by ID.
        #[arg(long, conflicts_with_all=["schema","semantics","context"])]
        vocabulary: Option<String>,
        #[arg(long)]
        depth: Option<u8>,
    },
    /// Remove a file or folder by ID.
    Remove { index: String, file: u64 },
    /// Show effective publishing permissions. Copy the policy object to JSON to edit it.
    PublishingKeys { index: String },
    /// Start editing a followed shared index or update its local working copy.
    Checkout { index: String },
    /// Sign and publish the next version.
    Publish {
        index: String,
        key: String,
        /// Additional local key names for threshold approvals.
        #[arg(long)]
        also: Vec<String>,
        /// First publication with permissions, or a permission-only change.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Reviewed version hash. Required for changing existing permissions.
        #[arg(long, requires = "policy")]
        parent: Option<String>,
        #[arg(long)]
        passphrase_stdin: bool,
    },
    /// List the versions of an index, or what one of them changed.
    Versions {
        /// Local ID of your index, or the ID of one that you follow.
        index: String,
        /// Version number or hash, or "unpublished" for your changes since the last version.
        version: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Follow the latest available version by index ID or Nova URL. New signers require approval.
    #[command(alias = "fetch")]
    Follow {
        /// Permanent index ID, Nova URL, explicit version hash or - for a hidden or piped invite.
        #[arg(value_name = "INDEX")]
        version: String,
        /// Keep only the signed chain, directory and schema.
        #[arg(long)]
        light: bool,
        /// Publisher's public key, verified out of band.
        #[arg(long, value_name = "PUBLIC_KEY")]
        trust: Option<String>,
    },
    /// Preserve part or all of an index.
    Replicate {
        /// Index ID, version hash or - for a hidden or piped invite.
        index: String,
        #[arg(long, conflicts_with = "full")]
        budget: Option<String>,
        #[arg(long, conflicts_with = "content_only")]
        metadata_only: bool,
        #[arg(long)]
        content_only: bool,
        /// Hex prefix, repeatable. Without --budget, keep every match.
        #[arg(long, conflicts_with = "full")]
        prefix: Vec<String>,
        /// Remove the per-index limit. The global limit still applies.
        #[arg(long)]
        full: bool,
        /// Copies to keep: 3, or 4 in a preservation group.
        #[arg(long)]
        target: Option<u16>,
        /// Coordinate placement by group name and target.
        #[arg(long, requires = "domain", conflicts_with_all = ["prefix", "metadata_only", "content_only"])]
        group: Option<String>,
        /// Failure domain, such as building-a.
        #[arg(long, requires = "group")]
        domain: Option<String>,
        /// Allowed peer IDs, including this node. Repeat or separate with commas.
        #[arg(long, requires = "group", value_delimiter = ',')]
        member: Vec<String>,
        #[arg(long)]
        no_follow: bool,
        #[arg(long)]
        no_prioritize: bool,
        /// Verified public key of an unfamiliar publisher.
        #[arg(long)]
        trust: Option<String>,
    },
    /// Manage replicas and the global storage limit.
    Replication {
        #[command(subcommand)]
        action: ReplicationAction,
    },
    /// Unfollow an index by ID.
    Unfollow { index: String },
    /// Search by words or key:value prefixes.
    Search {
        #[arg(default_value = "")]
        query: String,
        #[arg(long)]
        index: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Pin pagination to a signed version.
        #[arg(long, requires = "index")]
        at: Option<String>,
        /// Send the query to peers for missing partitions.
        #[arg(long, conflicts_with = "verify")]
        distributed: bool,
        /// Fetch and evaluate records locally to detect omissions.
        #[arg(long)]
        verify: bool,
    },
    /// Download a .torrent file or magnet link directly without an index.
    DownloadTorrent {
        /// Leave this job paused until queue resume.
        #[arg(long)]
        paused: bool,
        source: String,
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// File or subfolder to take from a folder, repeatable. Defaults to everything.
        #[arg(long, value_name = "PATH")]
        only: Vec<String>,
    },
    /// Download by index and file ID.
    Download {
        /// Leave this job paused until queue resume.
        #[arg(long)]
        paused: bool,
        index: String,
        file: u64,
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// File or subfolder to take from a folder, repeatable. Defaults to everything.
        #[arg(long, value_name = "PATH")]
        only: Vec<String>,
    },
    /// Show transfer history, move a download or remove a transfer.
    History {
        /// Clear finished transfer history and keep downloaded files.
        #[arg(long, conflicts_with_all = ["move_from", "delete"])]
        clear: bool,
        /// Move the download at its recorded path, keeping its name.
        #[arg(long = "move", value_name = "SAVED_PATH", requires = "to", conflicts_with = "delete")]
        move_from: Option<PathBuf>,
        /// Existing destination directory for --move.
        #[arg(long, value_name = "FOLDER", requires = "move_from")]
        to: Option<PathBuf>,
        /// Remove one transfer and stop seeding its downloaded files on BitTorrent.
        #[arg(long, value_name = "SAVED_PATH")]
        delete: Option<PathBuf>,
        /// Also permanently delete this transfer's downloaded files.
        #[arg(long, requires = "delete")]
        delete_files: bool,
    },
    /// List extension settings.
    Settings,
    /// Restrict all exchanges to peers with a shared peering key.
    PrivateOnly { state: Option<Switch> },
    /// Exchange data compressed where that is faster, and compress new preserved copies. On by default.
    Compression { state: Option<Switch> },
    /// Show or limit the bandwidth of all transfers together, per second, e.g. 5MB or off.
    Bandwidth {
        #[arg(long)]
        download: Option<String>,
        #[arg(long)]
        upload: Option<String>,
    },
    /// Enable or disable a retrieval bridge. See settings for IDs.
    Bridge { id: String, state: Switch },
    /// Import one exact external file, verifying an independent BLAKE3 hash.
    ImportSource { index: String, locator: String, name: String, size: u64, blake3: String },
    /// Verify and retain another source for an existing public file.
    AttachSource {
        index: String,
        file: u64,
        locator: String,
        /// Exact member path for a folder entry.
        #[arg(long)]
        path: Option<String>,
    },
    /// Enable or disable verified Usenet imports and fallback downloads.
    Usenet { state: Switch },
    /// Fetch one NZB file and add it only if its size and independent BLAKE3 hash match.
    ImportNzb {
        index: String,
        nzb: PathBuf,
        name: String,
        size: u64,
        blake3: String,
        /// One-based file position in the NZB.
        #[arg(long, default_value_t = 1)]
        number: usize,
    },
    /// Fetch and verify a Usenet mirror for an existing local public entry.
    AttachNzb {
        index: String,
        file: u64,
        nzb: PathBuf,
        /// Exact path within a folder.
        #[arg(long)]
        path: Option<String>,
        /// One-based file position in the NZB.
        #[arg(long, default_value_t = 1)]
        number: usize,
    },
    /// View or change app-wide proxy, network binding and UPnP settings.
    Connection {
        /// Request UPnP port mappings for Nova and enabled bridges.
        #[arg(long)]
        upnp: Option<Switch>,
        /// Include available network interfaces and their IP addresses.
        #[arg(long)]
        list_interfaces: bool,
        #[command(flatten)]
        route: settings::ConnectionArgs,
    },
    /// Set shared Nova and BitTorrent seeding limits. Zero disables a limit.
    SeedingLimits {
        /// Uploaded file copies.
        #[arg(long, alias = "seed-ratio")]
        ratio: Option<f64>,
        /// Total time available for seeding.
        #[arg(long, alias = "seed-minutes")]
        minutes: Option<u32>,
        /// Time since the last upload.
        #[arg(long)]
        inactive_minutes: Option<u32>,
        /// Require every enabled limit instead of any one.
        #[arg(long)]
        require_all: Option<Switch>,
    },
    /// Configure the BitTorrent bridge. Seeding limits apply to Nova as well.
    Bittorrent {
        #[arg(required_if_eq("forward", "true"))]
        state: Option<Switch>,
        /// Legacy alias for connection --upnp. Applies to Nova and enabled bridges.
        #[arg(long)]
        forward: bool,
        /// Where peers connect. Nova uses the next port too.
        #[arg(long)]
        port: Option<u16>,
        /// Set the profile-wide upload ratio limit. Zero clears it.
        #[arg(long)]
        seed_ratio: Option<f64>,
        /// Set the profile-wide active seeding time. Zero clears it.
        #[arg(long)]
        seed_minutes: Option<u32>,
        #[command(flatten)]
        policy: settings::TorrentArgs,
        #[command(flatten, next_help_heading = "App-wide connection")]
        route: settings::ConnectionArgs,
    },
    /// List seeded torrents or stop sharing one while keeping its files.
    Seeding {
        #[arg(long, value_name = "INFOHASH")]
        stop: Option<String>,
    },
}

#[derive(Subcommand)]
enum ReplicationAction {
    /// Show replica coverage and disk usage.
    Status,
    /// Stop replicating an index and release its storage.
    Remove { index: String },
    /// Global storage limit, e.g. 25GB or off.
    Limit { size: String },
    /// Resume replication and refresh availability.
    Sync { index: String },
    /// Announce that this node will leave its preservation group, so others copy its data first.
    /// Once `status` shows no `retained_chunks` after a clean pass, it is safe to `remove`.
    Leave {
        index: String,
        /// Stay after all.
        #[arg(long)]
        cancel: bool,
    },
}

#[derive(ValueEnum, Clone, Copy)]
enum Switch {
    On,
    Off,
}

#[derive(Subcommand)]
enum KeysAction {
    /// Save keys to a file protected by a passphrase. The peer identity stays here.
    Export {
        file: PathBuf,
        /// Export one key by the ID that `keys` lists. Repeat for more.
        #[arg(long, value_name = "ID")]
        only: Vec<String>,
        /// Leave the file unencrypted.
        #[arg(long, conflicts_with = "passphrase_stdin")]
        unprotected: bool,
        #[arg(long)]
        passphrase_stdin: bool,
    },
    /// Add the keys of an exported file. Existing keys stay as they are.
    Import {
        file: PathBuf,
        /// Without a keystore, store signing keys unencrypted.
        #[arg(long)]
        unprotected: bool,
        #[arg(long)]
        passphrase_stdin: bool,
    },
    /// Turn asking with Windows Hello or Touch ID before each publish on or off.
    Ask {
        name: String,
        state: Switch,
        #[arg(long)]
        passphrase_stdin: bool,
    },
}

// Escape display controls without breaking JSON.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '\n' && nova_core::is_deceptive(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

fn password(stdin: bool, confirm: bool) -> Result<Zeroizing<String>, String> {
    let mut value = Zeroizing::new(String::new());
    if stdin {
        io::stdin().read_line(&mut value).map_err(|e| e.to_string())?;
        while value.ends_with(['\r', '\n']) {
            value.pop();
        }
    } else {
        *value = rpassword::prompt_password("Passphrase › ").map_err(|e| e.to_string())?;
        if confirm {
            let again = Zeroizing::new(rpassword::prompt_password("Confirm passphrase › ").map_err(|e| e.to_string())?);
            if value != again {
                return Err("The passphrases differ.".into());
            }
        }
    }
    if value.is_empty() {
        return Err("Empty passphrase. To go without one, use --unprotected.".into());
    }
    Ok(value)
}

/// Process arguments may expose invites to other users.
fn target(text: String) -> Result<Zeroizing<String>, String> {
    if text.trim().starts_with("nova-invite-") {
        return Err(
            "Invites hold keys, and other users can see command arguments. Use - and paste it when asked.".into()
        );
    }
    if text != "-" {
        return Ok(text.into());
    }
    let mut value = Zeroizing::new(String::new());
    if io::stdin().is_terminal() {
        *value = rpassword::prompt_password("Invite › ").map_err(|e| e.to_string())?;
    } else {
        io::stdin().read_line(&mut value).map_err(|e| e.to_string())?;
    }
    Ok(value.trim().to_owned().into())
}

fn key(new: bool, file: Option<PathBuf>, parse: fn(&str) -> Result<Secret, String>) -> Result<Option<Secret>, String> {
    let Some(file) = file else { return Ok(new.then(Secret::generate)) };
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    parse(&Zeroizing::new(text)).map(Some)
}

fn metadata(text: &str) -> Result<serde_json::Map<String, Value>, String> {
    serde_json::from_str(text).map_err(|e| format!("Expected a JSON object for --fields. {e}"))
}

fn keys(node: &Nova, action: KeysAction) -> Result<Value, String> {
    match action {
        KeysAction::Export { file, mut only, unprotected, passphrase_stdin } => {
            if only.is_empty() {
                let keys = node.all_keys()?;
                let unreadable = keys.iter().filter(|k| !k.readable).count();
                if unreadable > 0 {
                    eprintln!("nova: Leaving out {unreadable} keys that cannot be read.");
                }
                only = keys.into_iter().filter(|k| k.readable).map(|k| k.id).collect();
            }
            let secret = if unprotected { None } else { Some(password(passphrase_stdin, true)?) };
            let count = node.export_keys(&file, &only, secret.as_ref().map(|s| s.as_str()), false)?;
            Ok(json!({"exported":count,"file":file}))
        }
        KeysAction::Import { file, unprotected, passphrase_stdin } => {
            let backup = KeyBackup::read(&file)?;
            let secret = if backup.encrypted() { Some(password(passphrase_stdin, false)?) } else { None };
            let secret = secret.as_ref().map(|s| s.as_str());
            // Without a keystore, signing keys keep the passphrase of the file.
            Ok(json!(node.import_keys(&backup, secret, if unprotected { Some("") } else { secret })?))
        }
        KeysAction::Ask { name, state, passphrase_stdin } => {
            let key = node.keys()?.into_iter().find(|k| k.name == name).ok_or("Signing key not found.")?;
            let on = matches!(state, Switch::On);
            if on == (key.protection == Protection::Hello) {
                return Ok(json!(key));
            }
            if !on {
                return Ok(json!(node.protect_key(&name, None, KeyLock::Keystore)?));
            }
            let locked = key.protection == Protection::Passphrase;
            let secret = if locked { Some(password(passphrase_stdin, false)?) } else { None };
            Ok(json!(node.protect_key(&name, secret.as_ref().map(|s| s.as_str()), KeyLock::Hello)?))
        }
    }
}

fn resolved(record: Option<nova_core::ResolvedEntry>) -> Result<Value, String> {
    let record = record.ok_or("No such entry in the linked publication or history.")?;
    let mut value = json!(record);
    value["version_url"] = json!(record.version_url());
    Ok(value)
}

fn torrent_hit(node: &Nova, source: &str, stop: &nova_core::DownloadCancel) -> Result<nova_core::Hit, String> {
    let torrent = if source.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:")) {
        node.fetch_torrent(&nova_core::Magnet::parse(source)?, stop)?
    } else {
        node.read_torrent(source.as_ref())?
    };
    node.torrent_download(&torrent)
}

fn download(
    node: &Nova,
    hit: &nova_core::Hit,
    output: Option<PathBuf>,
    only: Vec<String>,
    mut progress: impl FnMut(&str, u64, u64) + Send,
) -> Result<Value, String> {
    let mut live = nova_core::live::Reporter::start(node.directory(), hit);
    let paths = node.download(hit, &only, output.as_deref(), |p| {
        if let Some(writer) = &mut live {
            writer.report(&p);
        }
        if let Some(f) = p.folder {
            progress(&f.name, f.done, f.total)
        } else {
            progress(&p.name, p.done, p.total)
        }
    })?;
    Ok(json!({"paths":paths}))
}

fn run(mut args: Args) -> Result<Value, String> {
    use Command::*;
    if args.remote && matches!(args.command, InitServiceKey { .. } | Service { .. }) {
        return Err("Service installation and credentials are managed locally".into());
    }
    if let InitServiceKey { file } = args.command {
        nova_core::create_service_key(&file)?;
        return Ok(json!({"created":file}));
    }
    if let Service { action } = args.command {
        return service::manage(action);
    }
    let dir = match args.data_dir.take() {
        Some(dir) => dir,
        None => nova_core::data_dir()?,
    };
    if args.remote || matches!(args.command, Health | Stop | Queue { .. }) {
        return daemon::request(&dir, &args.command);
    }
    if matches!(args.command, Download { paused: true, .. } | DownloadTorrent { paused: true, .. }) {
        return Err("Use --remote with --paused".into());
    }
    let mut node = if let Some(path) = &args.master_key_file {
        Nova::open_with_master_key(dir, path)?
    } else {
        let node = Nova::open(dir)?;
        if let Err(e) = node.use_keystore() {
            if matches!(args.command, Serve) && std::env::var_os("NOVA_KEYSTORE").is_none_or(|v| v != "0") {
                return Err(format!(
                    "Cannot serve without a keystore. Use a service profile and --master-key-file. {e}"
                ));
            }
            if matches!(args.command, Keygen { .. } | Create { .. } | Keys { action: Some(KeysAction::Import { .. }) })
            {
                eprintln!(
                    "nova: No system keystore, so keys without a passphrase are stored unencrypted. {}",
                    printable(&e)
                );
            }
        }
        node
    };
    let lease = if matches!(args.command, Serve) {
        node.check_service_keys()?;
        Some(daemon::acquire(node.directory())?)
    } else {
        None
    };
    let unreadable = node.unreadable_keys();
    if unreadable > 0 {
        eprintln!("nova: {unreadable} keys cannot be read, so some indexes may be missing. See nova keys.");
    }
    if let Resolve { url } = &args.command {
        // Local publications and cached history can be read without starting discovery.
        let local = node.resolve_url(url);
        let offline = args.no_lan && args.no_internet && args.bootstrap.is_empty() && args.seed_port.is_none();
        if local.is_ok()
            || offline
            || (nova_core::parse_url(url).is_none() && nova_core::parse_version_url(url).is_none())
        {
            return resolved(local?);
        }
    }
    if let Follow { version: text, .. } | Replicate { index: text, .. } = &mut args.command {
        *text = target(std::mem::take(text))?.to_string();
    }
    prepare_peers(&node, &args.command)?;
    if matches!(
        args.command,
        Serve
            | Checkout { .. }
            | Peers { .. }
            | Follow { .. }
            | Resolve { .. }
            | Download { .. }
            | Files { .. }
            | Replicate { .. }
            | Replication { action: ReplicationAction::Sync { .. } }
            | Search { distributed: true, .. }
            | Search { verify: true, .. }
    ) || matches!(&args.command, Publish { index,.. } if node.shared_publishing(index)?)
        || matches!(&args.command, Versions { index, version: Some(_), .. } if index.len() == 64)
    {
        let mut config = nova_core::DiscoveryConfig::from_env()?;
        if !args.bootstrap.is_empty() {
            config.bootstrap = args.bootstrap;
        }
        if let Some(port) = args.seed_port {
            config.seed_port = port;
        }
        config.no_lan |= args.no_lan;
        config.no_internet |= args.no_internet;
        node.connect_with(config, |update| eprintln!("{}", printable(&json!({"updated":update}).to_string())))?;
        if !matches!(args.command, Serve) {
            std::thread::sleep(Duration::from_secs(args.wait));
            let limit = Instant::now() + MEETING;
            while node.is_meeting_peers() && Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    if let Some(_lease) = lease {
        return daemon::serve(node);
    }
    execute(&node, args.command)
}

fn prepare_peers(node: &Nova, command: &Command) -> Result<(), String> {
    if let Command::Peers { estimate, autonat, relay, relay_connections, relay_kib } = command {
        let before = node.peer_assistance()?;
        let mut help = before;
        if let Some(value) = autonat {
            help.autonat = matches!(value, Switch::On);
        }
        if let Some(value) = relay {
            help.relay = matches!(value, Switch::On);
        }
        help.max_circuits = relay_connections.unwrap_or(help.max_circuits);
        help.circuit_kib = relay_kib.unwrap_or(help.circuit_kib);
        if help != before {
            node.set_peer_assistance(help)?;
        }
        if let Some(value) = estimate {
            node.set_peer_estimation(matches!(value, Switch::On))?;
        }
    }
    Ok(())
}

fn execute(node: &Nova, command: Command) -> Result<Value, String> {
    use Command::*;
    let mut last = None;
    let mut first = None;
    let mut progress = |label: &str, done: u64, total: u64| {
        if io::stderr().is_terminal()
            && (done == total || last.is_none_or(|t: Instant| t.elapsed() > Duration::from_millis(500)))
        {
            let (start, initial) = *first.get_or_insert_with(|| (Instant::now(), done));
            let speed = done.saturating_sub(initial) as f64 / start.elapsed().as_secs_f64().max(0.1);
            let eta = if speed >= 1. && done < total {
                format!("  ~{:.0} s left", (total - done) as f64 / speed)
            } else {
                String::new()
            };
            eprintln!("{}  {done}/{total}{eta}", label.escape_debug());
            last = Some(Instant::now());
        }
    };
    match command {
        Serve | InitServiceKey { .. } | Service { .. } | Health | Stop | Queue { .. } => {
            return Err("Invalid service operation".into())
        }
        Peers { .. } => {
            let mut result = json!({
                "peer_id": node.peer_id(),
                "peers": node.peers(),
                "peer_assistance": node.peer_assistance()?,
            });
            if let Some(estimate) = node.peer_estimate() {
                result["estimate"] = json!(estimate);
            }
            return Ok(result);
        }
        PeerId { generate, on_start } => {
            return Ok(json!(if generate {
                node.regenerate_peer_id()?
            } else if let Some(state) = on_start {
                node.set_new_peer_id_on_start(matches!(state, Switch::On))?
            } else {
                node.peer_identity()?
            }));
        }
        Keys { action: None } => {
            let keystore = node.keystore().map_or_else(|e| e, |()| "in use".into());
            let keys: Vec<_> = node
                .all_keys()?
                .iter()
                .map(|key| {
                    let mut value = json!(key);
                    value["algorithm"] = json!(key.kind.algorithm());
                    if key.kind == nova_core::KeyKind::Signing {
                        value["public_key"] = json!(key.public());
                    }
                    value
                })
                .collect();
            return Ok(json!({"keystore":keystore,"keys":keys}));
        }
        Keys { action: Some(action) } => return keys(node, action),
        Keygen { name, passphrase, passphrase_stdin, ask, unprotected } => {
            let typed = passphrase || passphrase_stdin || !(ask || unprotected || node.keystore().is_ok());
            let secret = if typed { Some(password(passphrase_stdin, true)?) } else { None };
            let lock = match &secret {
                Some(secret) => KeyLock::Passphrase(secret),
                None if ask => KeyLock::Hello,
                None => KeyLock::Keystore,
            };
            return Ok(json!(node.generate_locked_key(&name, lock)?));
        }
        Indexes => return Ok(json!({"own":node.indexes()?,"followed":node.followed()?})),
        Create { name, private, encrypted, peering_key_file, encryption_key_file } => {
            let keys = KeySet {
                peering: key(private, peering_key_file, KeySet::parse_peering)?,
                encryption: key(encrypted, encryption_key_file, KeySet::parse_encryption)?,
            };
            return Ok(json!(node.create_private_index(&name, &keys)?));
        }
        Invite { index, storage_only } => {
            return Ok(json!({"invite":node.invite(&index, !storage_only)?.as_str()}));
        }
        IndexKeys { index } => {
            let keys = node.index_keys(&index)?;
            return Ok(json!({
                "peering": keys.peering_text().as_ref().map(|k| k.as_str()),
                "encryption": keys.encryption_text().as_ref().map(|k| k.as_str()),
            }));
        }
        Rename { index, name } => return Ok(json!(node.rename_index(&index, &name)?)),
        Delete { index } => node.delete_index(&index)?,
        Remove { index, file } => node.remove_file(&index, file)?,
        Add { index, paths, fields } => {
            return Ok(json!(node.add_files(&index, &paths, &metadata(&fields)?)?));
        }
        AddIndex { index, indexes, fields } => {
            return Ok(json!(node.add_indexes(&index, &indexes, &metadata(&fields)?)?));
        }
        AddFrom { index, source, file, path } => {
            let held = node.add_entry(&index, &node.file(&source, file)?, path.as_deref())?;
            return Ok(json!({"added":1,"stored":held}));
        }
        Import { index, paths, fields } => {
            return Ok(json!(node.import_torrents(&index, &paths, &metadata(&fields)?)?));
        }
        Files { index, file } => {
            let files = node.folder_files(&node.file(&index, file)?)?;
            let rows: Vec<_> = files.iter().map(|f| json!({"path":f.path,"size":f.size,"root":f.root()})).collect();
            return Ok(json!({"files":rows}));
        }
        PublishingKeys { index } => {
            let version = node
                .indexes()?
                .into_iter()
                .find(|i| i.id == index)
                .and_then(|i| i.published.map(|p| p.id))
                .or_else(|| node.followed().ok()?.into_iter().find(|i| i.index_id == index).map(|i| i.version));
            return Ok(json!({"version":version,"policy":node.publishing_policy(&index)?}));
        }
        Checkout { index } => return Ok(json!(node.update_working_copy(&index)?)),
        Publish { index, key, also, policy, parent, passphrase_stdin } => {
            let change = policy
                .map(|path| {
                    let data = std::fs::read(path).map_err(|e| e.to_string())?;
                    serde_json::from_slice::<nova_core::PublishingPolicy>(&data)
                        .map(|p| (parent.as_deref(), p))
                        .map_err(|e| e.to_string())
                })
                .transpose()?;
            let keys = node.keys()?;
            let mut unlocked = vec![];
            for name in std::iter::once(key).chain(also) {
                let k = keys.iter().find(|k| k.name == name).ok_or("Signing key not found.")?;
                let secret = if k.protection == Protection::Passphrase {
                    Some(password(passphrase_stdin, false)?)
                } else {
                    None
                };
                unlocked.push((name, secret));
            }
            let credentials: Vec<_> =
                unlocked.iter().map(|(name, p)| (name.as_str(), p.as_ref().map(|v| v.as_str()))).collect();
            return Ok(json!(node.publish_signed(&index, &credentials, change)?));
        }
        Fields { index, file, fields } => {
            node.set_fields(&index, file, serde_json::from_str(&fields).map_err(|e| e.to_string())?)?
        }
        Versions { index, version, limit, offset } => {
            let Some(version) = version else { return Ok(json!(node.versions(&index)?)) };
            if version == "unpublished" {
                return Ok(json!(node.unpublished_changes(&index, offset, limit)?));
            }
            let versions = node.versions(&index)?;
            let found = versions.iter().find(|v| v.id == version || v.seq.to_string() == version);
            let id = &found.ok_or("This index has no such version")?.id;
            return Ok(json!(node.version_changes(&index, id, offset, limit)?));
        }
        Jsonld { index } => {
            let mut out = io::BufWriter::new(io::stdout().lock());
            node.write_jsonld(&index, &mut out)?;
            std::io::Write::flush(&mut out).map_err(|e| e.to_string())?;
            return Ok(Value::Null);
        }
        Shapes { index } => return Ok(node.index_config(&index)?.shapes()),
        Context { index } => return Ok(node.index_config(&index)?.context()),
        Related { index, file } => return Ok(json!(node.related(&node.file(&index, file)?)?)),
        Resolve { url } => return resolved(node.resolve_url(&url)?),
        Sparql { query, index } => return node.sparql(index.as_deref(), &query),
        Configure { index, schema, depth, semantics, vocabulary, context } => {
            let mut config = node.index_config(&index)?;
            let change =
                schema.is_some() || depth.is_some() || semantics.is_some() || vocabulary.is_some() || context.is_some();
            if let Some(source) = vocabulary {
                node.import_vocabulary(&index, &source, &mut config)?;
            }
            if let Some(json) = semantics {
                config.semantics = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            }
            if let Some(d) = depth {
                config.depth = d
            }
            if let Some(json) = schema {
                config.schema = serde_json::from_str(&json).map_err(|e| e.to_string())?
            }
            if let Some(json) = context {
                config.import_context(&serde_json::from_str(&json).map_err(|e| e.to_string())?)?;
            }
            if change {
                node.configure(&index, &config)?
            }
            return Ok(json!(config));
        }
        Replicate {
            mut index,
            budget,
            prefix,
            metadata_only,
            content_only,
            full,
            target,
            group,
            domain,
            member,
            no_follow,
            no_prioritize,
            trust,
        } => {
            let policy = Policy {
                target: target.unwrap_or(Policy::default_target(group.is_some())),
                group: group.map(|name| nova_core::replication::PreservationGroup {
                    name,
                    domain: domain.unwrap_or_default(),
                    members: member,
                }),
                metadata: !content_only,
                content: !metadata_only,
                follow: !no_follow,
                prioritize: !no_prioritize,
                budget: match budget {
                    Some(s) => Some(bytes(&s)?),
                    None if full || !prefix.is_empty() => None,
                    None => Some(1_000_000_000),
                },
                prefixes: prefix,
            };
            policy.validate()?;
            if let Some(k) = node.followed()?.iter().find(|k| k.index_id == index || k.version == index) {
                if trust.is_some_and(|s| s != k.signer) {
                    return Err("Signer mismatch".into());
                }
                index = k.index_id.clone();
            } else {
                match node.follow_for_replication(&index, trust.as_deref())? {
                    FetchOutcome::Done { index: i } => index = i.index_id,
                    FetchOutcome::NeedsTrust { signer, .. } => {
                        return Err(format!("Verify signer before repeating with --trust {signer}"))
                    }
                }
            }
            return Ok(json!(node.replicate(&index, policy)?));
        }
        Replication { action } => {
            match action {
                ReplicationAction::Status => {}
                ReplicationAction::Limit { size } => {
                    node.replication_limit(if size == "off" { None } else { Some(bytes(&size)?) })?
                }
                ReplicationAction::Remove { index } => node.remove_replication(&index)?,
                ReplicationAction::Leave { index, cancel } => node.leave_group(&index, !cancel)?,
                ReplicationAction::Sync { index } => {
                    let status = node
                        .replication_status()?
                        .datasets
                        .into_iter()
                        .find(|s| s.index_id == index)
                        .ok_or("Unknown allocation")?;
                    node.replicate(&index, status.policy)?;
                }
            }
            return Ok(json!(node.replication_status()?));
        }
        Follow { version, trust, light } => {
            let result = if light {
                node.fetch_light(&version, trust.as_deref())?
            } else {
                node.fetch(&version, trust.as_deref(), |done, total| progress("Manifests", done, total))?
            };
            if let FetchOutcome::NeedsTrust { signer, .. } = result {
                return Err(format!(
                    "Unknown signer. Verify this public key with the publisher before repeating with --trust {signer}"
                ));
            }
            return Ok(json!(result));
        }
        Unfollow { index } => node.unfollow(&index)?,
        Search { query, index, limit, offset, distributed, verify, at } => {
            let mode = if distributed {
                SearchMode::Distributed
            } else if verify {
                SearchMode::Verify
            } else {
                SearchMode::Local
            };
            return Ok(json!(node.search_at(index.as_deref(), &query, limit, offset, mode, at.as_deref())?));
        }
        Download { index, file, output, only, .. } => {
            let hit = node.file(&index, file)?;
            return download(node, &hit, output, only, progress);
        }
        DownloadTorrent { source, output, only, .. } => {
            let hit = torrent_hit(node, &source, &nova_core::DownloadCancel::new())?;
            return download(node, &hit, output, only, progress);
        }
        PrivateOnly { state } => {
            if let Some(state) = state {
                node.set_private_peers_only(matches!(state, Switch::On))?;
            }
            return Ok(json!({"private_only":node.private_peers_only()?}));
        }
        Compression { state } => {
            if let Some(state) = state {
                node.set_compression(matches!(state, Switch::On))?;
            }
            return Ok(json!({"compression":node.compression()?}));
        }
        Bandwidth { download, upload } => {
            let mut limits = node.bandwidth()?;
            for (text, limit) in [(download, &mut limits.download), (upload, &mut limits.upload)] {
                if let Some(text) = text {
                    *limit = if text.eq_ignore_ascii_case("off") { None } else { Some(bytes(&text)?) };
                }
            }
            node.set_bandwidth(limits)?;
            return Ok(json!(limits));
        }
        Settings => return Ok(json!(node.extensions()?)),
        Bridge { id, state } => {
            node.set_extension(&id, matches!(state, Switch::On))?;
            return Ok(json!(node.extensions()?));
        }
        ImportSource { index, locator, name, size, blake3 } => {
            return Ok(json!(node.import_source(&index, &locator, &name, size, &blake3)?));
        }
        AttachSource { index, file, locator, path } => {
            node.attach_source(&index, file, path.as_deref(), &locator)?;
            return Ok(json!({"attached":true}));
        }
        Usenet { state } => {
            node.set_extension(nova_core::USENET, matches!(state, Switch::On))?;
            return Ok(json!(node.extensions()?));
        }
        ImportNzb { index, nzb, number, name, size, blake3 } => {
            return Ok(json!(node.import_nzb(&index, &nzb, number, &name, size, &blake3)?));
        }
        AttachNzb { index, file, nzb, number, path } => {
            node.attach_nzb(&index, file, path.as_deref(), &nzb, number)?;
            return Ok(json!({"attached":true}));
        }
        CreateTorrent { data, output, tracker, private, seed } => {
            let torrent = nova_core::Torrent::create(&data, &output, &tracker, private)?;
            let entry = if let Some(id) = seed {
                let hit = node.add_torrent(&id, &torrent)?.0;
                node.seed_existing(&hit, &data)?;
                Some(hit.file.id)
            } else {
                None
            };
            return Ok(
                json!({"path":output,"infohash":torrent.infohash(),"files":torrent.files,"size":torrent.size,"entry":entry}),
            );
        }
        SeedTorrent { index, torrent, data } => {
            let torrent = node.read_torrent(&torrent)?;
            let (hit, _) = node.add_torrent(&index, &torrent)?;
            node.seed_existing(&hit, &data)?;
            return Ok(json!({"infohash":torrent.infohash(),"entry":hit.file.id,"size":torrent.size}));
        }
        TorrentStatus { index, file } => {
            let status = node.torrent_status(&node.file(&index, file)?)?.ok_or("This entry is not a torrent.")?;
            return Ok(json!(status));
        }
        Connection { list_interfaces, route, upnp } => {
            let mut connection = node.connection_settings()?;
            route.apply(&mut connection)?;
            if let Some(value) = upnp {
                connection.upnp = matches!(value, Switch::On);
            }
            let mut result = json!({"connection":connection});
            if list_interfaces {
                result["interfaces"] = json!(nova_core::ConnectionSettings::interfaces());
            }
            node.set_connection_settings(connection)?;
            return Ok(result);
        }
        SeedingLimits { ratio, minutes, inactive_minutes, require_all } => {
            let before = node.seeding_limits()?;
            let mut limits = before;
            if let Some(value) = ratio {
                limits.seed_ratio = value;
            }
            if let Some(value) = minutes {
                limits.seed_minutes = value;
            }
            if let Some(value) = inactive_minutes {
                limits.inactive_minutes = value;
            }
            if let Some(value) = require_all {
                limits.require_all = matches!(value, Switch::On);
            }
            if before != limits {
                node.set_seeding_limits(limits)?;
            }
            return Ok(json!(limits));
        }
        Bittorrent { state, forward, port, seed_ratio, seed_minutes, route, policy } => {
            let before = node.torrent_settings()?;
            let mut options = before.clone();
            if let Some(ratio) = seed_ratio {
                options.seed_ratio = ratio;
            }
            if let Some(minutes) = seed_minutes {
                options.seed_minutes = minutes;
            }
            route.apply(&mut options.connection)?;
            policy.apply(&mut options)?;
            options.validate()?;
            if port.is_some_and(|p| !nova_core::TORRENT_PORTS.contains(&p)) {
                return Err("Choose a port from 1024 to 65534.".into());
            }
            if before != options {
                node.set_torrent_settings(options.clone())?;
            }
            if let Some(state) = state {
                let on = matches!(state, Switch::On);
                if forward {
                    node.set_option(BITTORRENT, FORWARD, on)?;
                    options.connection.upnp = on;
                } else {
                    node.set_extension(BITTORRENT, on)?;
                }
            }
            if let Some(port) = port {
                node.set_torrent_port(port)?;
            }
            let mut torrent = json!(options);
            // The fetched cache is local and can contain personal tracker keys.
            torrent.as_object_mut().unwrap().remove("tracker_list");
            torrent["proxy"] = json!(options.connection.proxy);
            return Ok(
                json!({"extensions":node.extensions()?,"port":node.torrent_port()?,"torrent":torrent,"connection":options.connection}),
            );
        }
        Seeding { stop: Some(infohash) } => {
            let freed = node.stop_seeding_torrent(&infohash, None)?;
            return Ok(json!({"freed":freed}));
        }
        Seeding { stop: None } => return Ok(json!(node.seeded()?)),
        History { clear: true, .. } => node.clear_history(&[])?,
        History { move_from: Some(path), to: Some(folder), .. } => {
            let new = std::path::absolute(folder).map_err(|e| e.to_string())?;
            node.change_transfer(&node.transfer_at(&path)?, &nova_core::TransferChange::SetLocation(new))?;
        }
        History { delete: Some(path), delete_files, .. } => {
            node.change_transfer(
                &node.transfer_at(&path)?,
                &nova_core::TransferChange::Delete { files: delete_files },
            )?;
        }
        History { .. } => return Ok(json!(node.history()?)),
    }
    Ok(json!({"ok":true}))
}

fn main() -> std::process::ExitCode {
    let args = Args::parse();
    #[cfg(windows)]
    if args.windows_service {
        return service::dispatch();
    }
    let health = matches!(args.command, Command::Health);
    let streaming = matches!(args.command, Command::Jsonld { .. });
    match run(args) {
        Ok(_) if streaming => std::process::ExitCode::SUCCESS,
        Ok(result) => {
            println!("{}", printable(&serde_json::to_string_pretty(&result).unwrap()));
            if health && result["ready"] == false {
                std::process::ExitCode::FAILURE
            } else {
                std::process::ExitCode::SUCCESS
            }
        }
        Err(e) => {
            eprintln!("nova: {}", printable(&e));
            std::process::ExitCode::FAILURE
        }
    }
}

#[test]
fn help_and_version_use_the_same_command_on_windows_and_unix() {
    for executable in ["nova", "nova.exe"] {
        let help = Args::try_parse_from([executable, "--help"]).err().unwrap();
        assert!(help.to_string().contains("Usage: nova [OPTIONS] <COMMAND>"));
        let version = Args::try_parse_from([executable, "--version"]).err().unwrap();
        assert_eq!(version.to_string().trim(), concat!("nova ", env!("CARGO_PKG_VERSION")));
    }
}

#[test]
fn remote_text_cannot_drive_the_terminal() {
    let name = "a\u{1b}[2J\u{9b}1m\u{202e}gpj\n\u{7f}é";
    let shown = printable(&serde_json::to_string_pretty(&json!({ "name": name })).unwrap());
    assert!(!shown.chars().any(|c| c != '\n' && nova_core::is_deceptive(c)));
    assert_eq!(serde_json::from_str::<Value>(&shown).unwrap()["name"], name);
    assert_eq!(printable("x\u{1b}]0;y\u{7}\nz"), "x\\u001b]0;y\\u0007\nz");
}
