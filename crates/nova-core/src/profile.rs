use crate::{index, protocol};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// macOS lets a program open only 256 files and sockets at first, too few for many peers.
#[cfg(target_os = "macos")]
pub(super) fn allow_files() {
    // The most that `setrlimit` accepts there.
    const MOST: libc::rlim_t = 10_240;
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: both calls only use the structure.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < MOST {
            limit.rlim_cur = MOST.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

pub const APP_ID: &str = "net.tensorworks.nova";

/// Resolve the shared desktop and CLI profile, moving the previous default on first use.
pub fn data_dir() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("NOVA_DATA_DIR") {
        return Ok(path.into());
    }
    let local = dirs::data_local_dir().ok_or("Cannot locate the local data directory. Set NOVA_DATA_DIR.")?;
    default_profile(&local, dirs::data_dir().as_deref())
}

fn root_in(local: &Path) -> PathBuf {
    if cfg!(windows) {
        local.join("Tensorworks").join("Nova")
    } else {
        local.join(APP_ID)
    }
}

/// The folder that every default profile of this user shares.
pub(super) fn root() -> Result<PathBuf, String> {
    dirs::data_local_dir().map(|local| root_in(&local)).ok_or_else(|| "Cannot locate the local data directory.".into())
}

pub(super) fn default_profile(local: &Path, roaming: Option<&Path>) -> Result<PathBuf, String> {
    let root = root_in(local);
    // Only the matching wire format and database schema can share a profile.
    let version = format!("v{}-s{}", protocol::FORMAT, index::SCHEMA_VERSION);
    let current = root.join(&version);
    if current.try_exists().map_err(|e| format!("Cannot access {}. {e}", current.display()))? {
        return Ok(current);
    }
    if let Some(base) = roaming {
        let previous = base.join("com.evan.nova").join(version);
        if let Err(e) = migrate(&previous, &current) {
            // Another client may have completed the move during startup.
            if !current.is_dir() {
                return Err(format!(
                    "Cannot move the Nova profile from {} to {}. {e} Close other Nova clients and retry, or set NOVA_DATA_DIR to the previous folder.",
                    previous.display(), current.display()
                ));
            }
        }
    }
    Ok(current)
}

fn migrate(previous: &Path, current: &Path) -> io::Result<()> {
    match fs::symlink_metadata(previous) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return Err(io::Error::other("Expected a profile directory.")),
        Ok(_) => (),
    }

    // An older client may still be serving this profile or writing to it.
    let mut locks = Vec::new();
    for name in ["catalog.lock", "peer.lock", "replication.lock"] {
        let file = match File::options().read(true).write(true).open(previous.join(name)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        file.try_lock()?;
        locks.push(file);
    }

    fs::create_dir_all(current.parent().unwrap())?;
    // Windows prevents directory moves while any child file is open.
    #[cfg(windows)]
    drop(locks);
    // A single rename keeps the profile intact even if the move fails.
    fs::rename(previous, current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Nova;

    fn previous(base: &Path) -> PathBuf {
        base.join("com.evan.nova").join(format!("v{}-s{}", protocol::FORMAT, index::SCHEMA_VERSION))
    }

    #[test]
    fn moves_only_the_compatible_profile_and_preserves_its_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("Local");
        let roaming = tmp.path().join("Roaming");
        let old = previous(&roaming);
        let other = old.with_file_name("v1-s5");
        fs::create_dir_all(&other).unwrap();
        let node = Nova::open(&old).unwrap();
        let index = node.create_index("Photos").unwrap();
        let identity = node.set_new_peer_id_on_start(true).unwrap();
        let key = node.generate_key("owner", None).unwrap();
        drop(node);

        let profile = default_profile(&local, Some(&roaming)).unwrap();
        let app = if cfg!(windows) { "Tensorworks/Nova" } else { "net.tensorworks.nova" };
        assert_eq!(profile, local.join(app).join(old.file_name().unwrap()));
        assert!(!old.exists());
        assert!(other.is_dir());
        let reopened = Nova::open(&profile).unwrap();
        assert_eq!(reopened.indexes().unwrap()[0].id, index.id);
        assert_eq!(reopened.keys().unwrap()[0].public_key, key.public_key);
        let after = reopened.peer_identity().unwrap();
        assert_eq!(after.peer_id, identity.peer_id);
        assert!(after.new_id_on_start);
        assert_eq!(default_profile(&local, Some(&roaming)).unwrap(), profile);
    }

    #[test]
    fn existing_destination_wins_without_merging_or_replacing_either_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let current = default_profile(base, Some(base)).unwrap();
        let old = previous(base);
        Nova::open(&current).unwrap().create_index("Current").unwrap();
        Nova::open(&old).unwrap().create_index("Previous").unwrap();
        assert_eq!(default_profile(base, Some(base)).unwrap(), current);
        for (dir, name) in [(current, "Current"), (old, "Previous")] {
            let indexes = Nova::open(dir).unwrap().indexes().unwrap();
            assert_eq!(indexes.len(), 1);
            assert_eq!(indexes[0].name, name);
        }
    }

    #[test]
    fn active_profile_stays_in_place_until_the_next_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let old = previous(base);
        let current = default_profile(base, None).unwrap();
        fs::create_dir_all(&old).unwrap();
        let (_, lease) = crate::identity::Identity::start(&old).unwrap();
        let error = default_profile(base, Some(base)).unwrap_err();
        assert!(error.contains("Close other Nova clients"));
        assert!(old.is_dir());
        assert!(!current.exists());
        drop(lease);
        assert_eq!(default_profile(base, Some(base)).unwrap(), current);
        assert!(current.join("peer.key").is_file());
    }
}
