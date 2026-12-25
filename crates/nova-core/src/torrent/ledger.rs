//! What this device keeps to itself about torrents: trackers that hold a personal key, and which files it has.
use crate::{
    entry::{Source, TorrentSource},
    files::Hash,
    protocol::err,
};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap};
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
    if !personal.is_empty() {
        let mut db = open(base)?;
        let tx = db.transaction().map_err(err)?;
        for url in personal {
            tx.execute("INSERT OR IGNORE INTO trackers VALUES (?,?)", params![infohash, url]).map_err(err)?;
        }
        tx.commit().map_err(err)?;
    }
    Ok(public)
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

/// Note which stored file has the contents of a torrent's file, and whether to seed it.
pub(crate) fn hold(
    base: &Path,
    t: &TorrentSource,
    file: u64,
    root: &Hash,
    size: u64,
    seed: bool,
) -> Result<(), String> {
    let whole = TorrentSource { file: None, ..t.clone() };
    let whole = if t.infohash.len() == 32 { Source::TorrentV2(whole) } else { Source::Torrent(whole) };
    let mut db = open(base)?;
    let tx = db.transaction().map_err(err)?;
    let infohash = t.infohash.as_slice();
    tx.execute("INSERT OR REPLACE INTO torrents VALUES (?,?)", params![infohash, whole.to_json().to_string()])
        .map_err(err)?;
    tx.execute(
        "INSERT INTO files VALUES (?,?,?,?,?) ON CONFLICT(infohash,file) DO UPDATE SET
        root=excluded.root,size=excluded.size,seed=max(seed,excluded.seed)",
        params![infohash, file as i64, root, size as i64, seed],
    )
    .map_err(err)?;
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

/// Forget which stored files belong to a torrent, all of them or one. Returns them.
pub(crate) fn release(base: &Path, infohash: &[u8], file: Option<u64>) -> Result<Vec<(Hash, u64)>, String> {
    if !path(base).is_file() {
        return Ok(vec![]);
    }
    let db = open(base)?;
    let mut stmt = db
        .prepare("DELETE FROM files WHERE infohash=?1 AND (?2 IS NULL OR file=?2) RETURNING root,size")
        .map_err(err)?;
    let rows = stmt
        .query_map(params![infohash, file.map(|n| n as i64)], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))
        .map_err(err)?;
    let files = rows.collect::<Result<_, _>>().map_err(err)?;
    db.execute("DELETE FROM torrents WHERE infohash NOT IN (SELECT infohash FROM files)", []).map_err(err)?;
    Ok(files)
}

/// Whether a stored file still belongs to a torrent.
pub(crate) fn uses(base: &Path, root: &Hash) -> Result<bool, String> {
    open(base)?.query_row("SELECT EXISTS(SELECT 1 FROM files WHERE root=?)", [root], |r| r.get(0)).map_err(err)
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

        hold(base, &t, 3, &[3; 32], 30, true).unwrap();
        hold(base, &t, 1, &[1; 32], 10, true).unwrap();
        hold(base, &t, 2, &[2; 32], 20, false).unwrap();
        hold(base, &other, 0, &[1; 32], 10, true).unwrap();
        assert_eq!(held(base, &[7; 20], Some(2)), HashMap::from([(2, ([2; 32], 20))]));
        assert_eq!(held(base, &[7; 20], None).len(), 3);
        assert!(held(base, &[8; 20], Some(2)).is_empty());
        let all = seeds(base).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].source, TorrentSource { file: None, ..t.clone() });
        assert_eq!(all[0].files, BTreeMap::from([(1, ([1; 32], 10)), (3, ([3; 32], 30))]));
        // Another download without seeding does not end it.
        hold(base, &t, 3, &[3; 32], 30, false).unwrap();
        assert_eq!(seeds(base).unwrap(), all);
        assert_eq!(release(base, &[7; 20], Some(1)).unwrap(), [([1; 32], 10)]);
        assert!(uses(base, &[1; 32]).unwrap() && !uses(base, &[9; 32]).unwrap());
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
