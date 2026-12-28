//! What this device keeps to itself about torrents: trackers that hold a personal key, and which files it has.
use crate::{
    entry::{Source, TorrentSource},
    files::Hash,
    protocol::err,
};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A torrent of which this device seeds these files, by number, hash and size.
#[derive(Clone, PartialEq, Debug)]
pub(crate) struct Seed {
    pub source: TorrentSource,
    pub files: BTreeMap<u64, (Hash, u64)>,
}

pub(crate) fn path(base: &Path) -> PathBuf {
    base.join("torrents.sqlite")
}

pub(crate) fn open(base: &Path) -> Result<Connection, String> {
    let path = path(base);
    // Its trackers can stand for an account, so other users of this computer may not read them.
    #[cfg(unix)]
    if !path.exists() {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::File::options().create(true).append(true).mode(0o600).open(&path);
    }
    let db = crate::database::open(&path)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS trackers(infohash BLOB, url TEXT, PRIMARY KEY(infohash,url)) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS torrents(infohash BLOB PRIMARY KEY, source TEXT) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS files(
            infohash BLOB, file INTEGER, root BLOB, size INTEGER, seed INTEGER, PRIMARY KEY(infohash,file)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS files_root ON files(root);",
    )
    .map_err(err)?;
    Ok(db)
}

/// Changes whenever something is written here.
pub(crate) fn stamp(base: &Path) -> Option<[Option<(SystemTime, u64)>; 2]> {
    let read = |path: PathBuf| std::fs::metadata(path).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
    let path = path(base);
    let log = path.with_extension("sqlite-wal");
    read(path).map(|main| [Some(main), read(log)])
}

/// Whether the address of a tracker may identify a person. Private trackers put a key in the path, the query or the
/// name of the host. One that is taken for personal by mistake still works on this device.
pub(crate) fn is_personal(tracker: &str) -> bool {
    let Ok(url) = url::Url::parse(tracker) else { return true };
    let key = |text: &str| {
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word.len() >= 24 || (word.len() >= 12 && word.bytes().any(|b| b.is_ascii_digit())))
    };
    !url.username().is_empty()
        || url.password().is_some()
        || url.query_pairs().any(|(_, value)| !value.is_empty())
        || url.query().is_some_and(key)
        || url.fragment().is_some()
        || key(url.path())
        || url.domain().is_some_and(|host| host.rsplit('.').skip(1).any(key))
}

/// The trackers that anyone may know, after noting down the others here.
pub(crate) fn separate(
    base: &Path,
    infohash: &[u8],
    trackers: Vec<String>,
    private: bool,
) -> Result<Vec<String>, String> {
    let (personal, public): (Vec<_>, Vec<_>) = trackers.into_iter().partition(|t| private || is_personal(t));
    remember_trackers(base, infohash, personal)?;
    Ok(public)
}

pub(super) fn remember_trackers(base: &Path, infohash: &[u8], trackers: Vec<String>) -> Result<(), String> {
    if !trackers.is_empty() {
        let mut db = open(base)?;
        let tx = db.transaction().map_err(err)?;
        for url in trackers {
            tx.execute("INSERT OR IGNORE INTO trackers VALUES (?,?)", params![infohash, url]).map_err(err)?;
        }
        tx.commit().map_err(err)?;
    }
    Ok(())
}

/// A source with all trackers that this device knows for it.
pub(crate) fn with_trackers(base: &Path, t: &TorrentSource) -> TorrentSource {
    let mut t = t.clone();
    if !path(base).is_file() {
        return t;
    }
    let read = || -> Result<Vec<String>, String> {
        let db = open(base)?;
        let mut stmt = db.prepare("SELECT url FROM trackers WHERE infohash=?").map_err(err)?;
        let rows = stmt.query_map([t.infohash.as_slice()], |r| r.get(0)).map_err(err)?;
        rows.collect::<Result<_, _>>().map_err(err)
    };
    match read() {
        Ok(mut own) => {
            // A client that uses only one tracker should use the one that knows this person.
            t.trackers.retain(|url| !own.contains(url));
            own.append(&mut t.trackers);
            own.truncate(64);
            t.trackers = own;
        }
        Err(e) => eprintln!("Torrent trackers: {e}"),
    }
    t
}

/// Enroll a verified file for seeding.
pub(crate) fn hold(base: &Path, t: &TorrentSource, file: u64, root: &Hash, size: u64) -> Result<(), String> {
    hold_all(base, t, &[(file, *root, size)])
}

/// A verified folder becomes available as one transaction, including shared boundary pieces.
pub(super) fn hold_all(base: &Path, t: &TorrentSource, files: &[(u64, Hash, u64)]) -> Result<(), String> {
    crate::seeding::remember(base, files.iter().map(|&(_, root, size)| (root, size)))?;
    let whole = TorrentSource { file: None, ..t.clone() };
    let whole = if t.infohash.len() == 32 { Source::TorrentV2(whole) } else { Source::Torrent(whole) };
    let mut db = open(base)?;
    let tx = db.transaction().map_err(err)?;
    let infohash = t.infohash.as_slice();
    tx.execute("INSERT OR REPLACE INTO torrents VALUES (?,?)", params![infohash, whole.to_json().to_string()])
        .map_err(err)?;
    for &(file, root, size) in files {
        tx.execute(
            "INSERT INTO files VALUES (?,?,?,?,1) ON CONFLICT(infohash,file) DO UPDATE SET
        root=excluded.root,size=excluded.size,seed=1",
            params![infohash, file as i64, root, size as i64],
        )
        .map_err(err)?;
    }
    tx.commit().map_err(err)
}

/// The stored files with the contents of a torrent's files, of all or one.
pub(crate) fn held(base: &Path, infohash: &[u8], file: Option<u64>) -> HashMap<u64, (Hash, u64)> {
    if !path(base).is_file() {
        return HashMap::new();
    }
    let find = || -> Result<HashMap<u64, (Hash, u64)>, String> {
        let db = open(base)?;
        let mut stmt = db
            .prepare("SELECT file,root,size FROM files WHERE infohash=?1 AND (?2 IS NULL OR file=?2)")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![infohash, file.map(|n| n as i64)], |r| {
                Ok((r.get::<_, i64>(0)? as u64, (r.get(1)?, r.get::<_, i64>(2)? as u64)))
            })
            .map_err(err)?;
        rows.collect::<Result<_, _>>().map_err(err)
    };
    find().unwrap_or_default()
}

pub(super) fn seed_size(base: &Path, hash: &[u8]) -> Result<u64, String> {
    if !path(base).is_file() {
        return Ok(0);
    }
    open(base)?
        .query_row("SELECT coalesce(sum(size),0) FROM files WHERE infohash=? AND seed", [hash], |r| {
            Ok(r.get::<_, i64>(0)? as u64)
        })
        .map_err(err)
}

pub(crate) fn seeds(base: &Path) -> Result<Vec<Seed>, String> {
    if !path(base).is_file() {
        return Ok(vec![]);
    }
    let db = open(base)?;
    let mut stmt = db
        .prepare(
            "SELECT f.infohash,file,root,size,source FROM files f JOIN torrents t ON t.infohash=f.infohash
            WHERE seed ORDER BY f.infohash,file",
        )
        .map_err(err)?;
    let mut rows = stmt.query([]).map_err(err)?;
    let mut all: Vec<Seed> = vec![];
    while let Some(row) = rows.next().map_err(err)? {
        let infohash: Vec<u8> = row.get(0).map_err(err)?;
        let file = row.get::<_, i64>(1).map_err(err)? as u64;
        let held = (row.get(2).map_err(err)?, row.get::<_, i64>(3).map_err(err)? as u64);
        if let Some(last) = all.last_mut().filter(|s| s.source.infohash.as_slice() == infohash) {
            last.files.insert(file, held);
            continue;
        }
        let json: String = row.get(4).map_err(err)?;
        let source = serde_json::from_str(&json).map_err(err).and_then(|json| Source::from_json(&json))?;
        let source = source.torrent().ok_or("Invalid seed")?.clone();
        all.push(Seed { source, files: BTreeMap::from([(file, held)]) });
    }
    Ok(all)
}

/// Whether files of these torrents are seeded, of all or the one that is named.
pub(crate) fn are_seeded(base: &Path, torrents: &[Option<TorrentSource>]) -> Result<Vec<bool>, String> {
    if !path(base).is_file() {
        return Ok(vec![false; torrents.len()]);
    }
    let db = open(base)?;
    let mut stmt = db
        .prepare("SELECT EXISTS(SELECT 1 FROM files WHERE infohash=?1 AND (?2 IS NULL OR file=?2) AND seed)")
        .map_err(err)?;
    let mut find = |t: &Option<TorrentSource>| match t {
        Some(t) => stmt.query_row(params![t.infohash.as_slice(), t.file.map(|n| n as i64)], |r| r.get(0)).map_err(err),
        None => Ok(false),
    };
    torrents.iter().map(&mut find).collect()
}

/// Only check whether a listing occurs elsewhere if it is still being seeded.
pub(super) fn active(base: &Path, candidates: HashSet<Vec<u8>>) -> Result<HashSet<Vec<u8>>, String> {
    let db = open(base)?;
    let mut query = db.prepare("SELECT EXISTS(SELECT 1 FROM files WHERE infohash=? AND seed)").map_err(err)?;
    let mut active = HashSet::new();
    for hash in candidates {
        if query.query_row([&hash], |row| row.get::<_, bool>(0)).map_err(err)? {
            active.insert(hash);
        }
    }
    Ok(active)
}

/// Stop sharing the torrent while keeping its verified files.
pub(crate) fn retire_in(db: &Connection, hash: &[u8]) -> Result<(), String> {
    db.execute("UPDATE files SET seed=0 WHERE infohash=? AND seed", [hash]).map_err(err)?;
    Ok(())
}

pub(super) fn retire(base: &Path, hash: &[u8]) -> Result<(), String> {
    retire_in(&open(base)?, hash)
}

/// Withdraw a selection together so the seeder never reloads a half-edited folder.
pub(super) fn release(base: &Path, infohash: &[u8], selection: Option<&[u64]>) -> Result<Vec<(Hash, u64)>, String> {
    if !path(base).is_file() {
        return Ok(vec![]);
    }
    let mut db = open(base)?;
    let tx = db.transaction().map_err(err)?;
    let mut files = Vec::new();
    {
        let sql = if selection.is_some() {
            "DELETE FROM files WHERE infohash=?1 AND file=?2 RETURNING root,size"
        } else {
            "DELETE FROM files WHERE infohash=?1 RETURNING root,size"
        };
        let mut stmt = tx.prepare(sql).map_err(err)?;
        stmt.raw_bind_parameter(1, infohash).map_err(err)?;
        let mut remove = |number: Option<u64>| -> Result<(), String> {
            if let Some(n) = number {
                stmt.raw_bind_parameter(2, n as i64).map_err(err)?;
            }
            let mut rows = stmt.raw_query();
            while let Some(row) = rows.next().map_err(err)? {
                files.push((row.get(0).map_err(err)?, row.get::<_, i64>(1).map_err(err)? as u64));
            }
            Ok(())
        };
        if let Some(numbers) = selection {
            for &n in numbers {
                remove(Some(n))?;
            }
        } else {
            remove(None)?;
        }
    }
    tx.execute(
        "DELETE FROM torrents WHERE infohash=?1 AND NOT EXISTS(SELECT 1 FROM files WHERE infohash=?1)",
        [infohash],
    )
    .map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(files)
}

/// Check all released files with a single connection, including shared folder contents.
pub(super) fn unused(base: &Path, files: &[(Hash, u64)]) -> Result<HashSet<Hash>, String> {
    let db = open(base)?;
    let mut check = db.prepare("SELECT EXISTS(SELECT 1 FROM files WHERE root=?)").map_err(err)?;
    let mut unused = HashSet::new();
    for (root, _) in files {
        if !check.query_row([root], |r| r.get::<_, bool>(0)).map_err(err)? {
            unused.insert(*root);
        }
    }
    Ok(unused)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_with_a_key_are_personal() {
        for url in [
            "udp://tracker.opentrackr.org:1337/announce",
            "http://bt1.archive.org:6969/announce",
            "https://tracker.example.org:443/announce.php",
            "http://bt.example.ru/ann?magnet",
            "udp://open.stealth.si:80/announce",
            "wss://tracker.openwebtorrent.com",
            "http://[2001:db8::1]:80/announce",
        ] {
            assert!(!is_personal(url), "{url}");
        }
        for url in [
            "https://tracker.example/0123456789abcdef0123456789abcdef/announce",
            "https://tracker.example/announce/a1b2c3d4e5f6a7",
            "https://tracker.example/announce.php?passkey=secret",
            "https://tracker.example/announce?0123456789abcdef",
            "https://user@tracker.example/announce",
            "https://user:pass@tracker.example/announce",
            "http://abcdefabcdefabcdefabcdefabcdef.tracker.example/announce",
            "http://tracker.example/announce#1",
            "not an address",
        ] {
            assert!(is_personal(url), "{url}");
        }
    }

    #[test]
    fn personal_trackers_and_seeds_stay_in_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let t = TorrentSource {
            file: Some(3),
            infohash: vec![7; 20].into(),
            trackers: vec!["udp://a.example:1".into()],
            info_root: vec![1; 32].into(),
            info_size: 9,
        };
        assert_eq!(with_trackers(base, &t), t);
        assert!(seeds(base).unwrap().is_empty() && release(base, &[7; 20], None).unwrap().is_empty());
        assert!(held(base, &[7; 20], None).is_empty());
        assert!(!path(base).exists(), "reading creates nothing");
        let key = "https://b.example/announce?passkey=1".to_string();
        let both = vec!["udp://a.example:1".to_string(), key.clone()];
        assert_eq!(separate(base, &[7; 20], both.clone(), false).unwrap(), t.trackers);
        assert_eq!(with_trackers(base, &t).trackers, [key.clone(), "udp://a.example:1".into()]);
        assert!(separate(base, &[8; 20], both, true).unwrap().is_empty());
        let other = TorrentSource { infohash: vec![8; 20].into(), trackers: vec![], ..t.clone() };
        assert_eq!(with_trackers(base, &other).trackers.len(), 2);

        hold(base, &t, 2, &[2; 32], 20).unwrap();
        retire(base, &t.infohash).unwrap();
        assert!(seeds(base).unwrap().is_empty());
        hold(base, &t, 3, &[3; 32], 30).unwrap();
        hold(base, &t, 1, &[1; 32], 10).unwrap();
        hold(base, &other, 0, &[1; 32], 10).unwrap();
        assert_eq!(held(base, &[7; 20], Some(2)), HashMap::from([(2, ([2; 32], 20))]));
        assert_eq!(held(base, &[7; 20], None).len(), 3);
        assert!(held(base, &[8; 20], Some(2)).is_empty());
        let all = seeds(base).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].source, TorrentSource { file: None, ..t.clone() });
        assert_eq!(all[0].files, BTreeMap::from([(1, ([1; 32], 10)), (3, ([3; 32], 30))]));
        // Downloading the same file again is idempotent.
        hold(base, &t, 3, &[3; 32], 30).unwrap();
        assert_eq!(seeds(base).unwrap(), all);
        assert_eq!(release(base, &[7; 20], Some(&[1])).unwrap(), [([1; 32], 10)]);
        assert_eq!(unused(base, &[([1; 32], 10), ([9; 32], 9)]).unwrap(), HashSet::from([[9; 32]]));
        assert_eq!(seeds(base).unwrap()[0].files.len(), 1);
        assert_eq!(release(base, &[7; 20], None).unwrap(), [([2; 32], 20), ([3; 32], 30)]);
        assert_eq!(seeds(base).unwrap().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(path(base)).unwrap().permissions().mode() & 0o077, 0);
        }
    }
}
