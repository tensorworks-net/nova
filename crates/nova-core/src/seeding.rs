//! One policy for the profile. Native seeds count by file root, BitTorrent seeds by infohash.
mod legacy;
use crate::{
    access, database,
    files::{Hash, Origin},
    protocol::err,
    Nova, TorrentSettings,
};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeedingLimits {
    pub seed_ratio: f64,
    pub seed_minutes: u32,
    pub inactive_minutes: u32,
    pub require_all: bool,
}

impl SeedingLimits {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !self.seed_ratio.is_finite() || self.seed_ratio < 0. {
            return Err("Enter a nonnegative seed ratio, or 0 for unlimited.".into());
        }
        Ok(())
    }

    pub(crate) fn reached(&self, size: u64, uploaded: u64, millis: u64, idle: u64) -> bool {
        let tests = [
            (self.seed_ratio > 0., size > 0 && uploaded as f64 / size as f64 >= self.seed_ratio),
            (self.seed_minutes > 0, millis >= u64::from(self.seed_minutes) * 60000),
            (self.inactive_minutes > 0, idle >= u64::from(self.inactive_minutes) * 60000),
        ];
        let any = tests.iter().any(|&(on, met)| on && met);
        any && (!self.require_all || tests.iter().all(|&(on, met)| !on || met))
    }

    pub(crate) fn apply(self, o: &mut TorrentSettings) {
        o.seed_ratio = self.seed_ratio;
        o.seed_minutes = self.seed_minutes;
        o.inactive_minutes = self.inactive_minutes;
        o.require_all = self.require_all;
    }
}

impl TorrentSettings {
    pub fn seeding_limits(&self) -> SeedingLimits {
        SeedingLimits {
            seed_ratio: self.seed_ratio,
            seed_minutes: self.seed_minutes,
            inactive_minutes: self.inactive_minutes,
            require_all: self.require_all,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        files::{hash_bytes, FileStore, RangeSource},
        net::Fetcher,
    };
    use std::net::{Ipv4Addr, SocketAddr};

    #[test]
    fn limits_apply_to_ranges_whole_files_and_batches_but_not_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let node = Nova::open(base).unwrap();
        let index = node.create_index("Library").unwrap();
        let data = b"some shared contents";
        let file = base.join("sample");
        std::fs::write(&file, data).unwrap();
        node.add_files(&index.id, std::slice::from_ref(&file), &Default::default()).unwrap();
        // Simulate a profile created before Nova kept upload counters.
        std::fs::remove_file(base.join(FILE)).unwrap();
        let root = hash_bytes(data);
        let meta = node.files.import_bytes(b"catalog record").unwrap().0;
        node.set_seeding_limits(SeedingLimits { seed_ratio: 1., ..Default::default() }).unwrap();
        let serve = |server: &crate::net::Server| {
            let client = FileStore::open(&base.join("reader/files")).unwrap();
            Fetcher::new(client, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, server.port)).into()])
        };
        let server = node.serve_direct().unwrap();
        let mut first = serve(&server);
        assert!(first.fetch_range(&root, 0, data.len() as u64).is_ok());
        let mut other = serve(&server);
        assert!(other.fetch_whole(&root).is_err());
        other.expect(vec![root, meta]);
        assert!(other.ahead(&root).is_none());
        assert_eq!(other.ahead(&meta).unwrap(), b"catalog record");
        assert!(other.fetch_range(&root, 0, data.len() as u64).is_err());
        assert!(other.fetch_whole(&meta).is_ok());
        drop((first, other, server));
        let server = node.serve_direct().unwrap();
        let mut after = serve(&server);
        assert!(after.fetch_whole(&root).is_err());
        node.set_seeding_limits(SeedingLimits { seed_ratio: 2., ..Default::default() }).unwrap();
        after.expect(vec![root, meta]);
        assert_eq!(after.ahead(&root).unwrap(), data);
        assert!(after.fetch_range(&root, 0, data.len() as u64).is_err());
        node.set_seeding_limits(Default::default()).unwrap();
        assert!(after.fetch_whole(&root).is_ok());
        assert_eq!(std::fs::read(file).unwrap(), data);
    }

    #[test]
    fn private_folder_members_and_bridge_fragments_share_the_policy_but_keep_separate_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let node = Nova::open(base).unwrap();
        let index = node
            .create_private_index(
                "Private",
                &access::IndexKeys { peering: Some(access::Secret::generate()), encryption: None },
            )
            .unwrap();
        let private = node.of(&index.id);
        let dir = base.join("example");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("inner"), b"abcde").unwrap();
        node.add_files(&index.id, &[dir], &Default::default()).unwrap();
        let hash = hash_bytes(b"abcde");
        let server = Session::start(base).unwrap();
        let tracked = || {
            server
                .db
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM seeds WHERE root=?", [hash], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(tracked(), 1);
        server.db.lock().unwrap().execute("DELETE FROM seeds", []).unwrap();
        server.migrate(&private.files).unwrap();
        assert_eq!(tracked(), 1);
        let policy = SeedingLimits { seed_ratio: 1., ..Default::default() };
        let mut first = server.reply(&private.dir, policy);
        assert!(first.allow(&hash, 5, Origin::Store));
        first.sent();
        assert!(!server.reply(&private.dir, policy).allow(&hash, 1, Origin::Store));
        remember(base, [(hash, 5)]).unwrap();
        assert!(server.reply(base, policy).allow(&hash, 5, Origin::Store));
        let block = [3; 32];
        let chunk = crate::files::RANGE_BYTES;
        // This block predates the counter database. Its first upload must count.
        for offset in [chunk, 0] {
            let mut part = server.reply(&private.dir, policy);
            assert!(part.allow_fragment(&block, offset, chunk + 15));
            part.sent();
        }
        assert!(!server.reply(&private.dir, policy).allow_fragment(&block, 0, chunk + 15));
    }

    #[test]
    fn online_time_omits_downtime_and_counts_concurrent_servers_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut first = Session::start(tmp.path()).unwrap();
        let mut other = Session::start(tmp.path()).unwrap();
        first.started = 1000;
        other.started = 2000;
        let tick = |s: &Session, now| s.tick_at(&s.db.lock().unwrap(), now).unwrap();
        assert_eq!(tick(&first, 4000), 3000);
        assert_eq!(tick(&other, 6000), 5000);
        assert_eq!(tick(&first, 6100), 5100);
        drop((first, other));
        let mut restart = Session::start(tmp.path()).unwrap();
        restart.started = 90000;
        assert_eq!(tick(&restart, 91000), 6100);
    }

    #[test]
    fn active_idle_and_ratio_are_independent_and_unsent_reservations_are_released() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let server = Session::start(base).unwrap();
        let a = [1; 32];
        let b = [2; 32];
        remember(base, [(a, 10), (b, 10)]).unwrap();
        let mut policy = SeedingLimits { seed_ratio: 1., ..Default::default() };
        let mut first = server.reply(base, policy);
        assert!(first.allow(&a, 10, Origin::Store));
        assert!(!server.reply(base, policy).allow(&a, 1, Origin::Store));
        assert!(server.reply(base, policy).allow(&b, 10, Origin::Store));
        drop(first);
        let mut retry = server.reply(base, policy);
        assert!(retry.allow(&a, 10, Origin::Store));
        retry.sent();
        policy.seed_ratio = 0.;
        policy.seed_minutes = 1;
        let advance = || {
            server.db.lock().unwrap().execute("UPDATE clock SET online=online+61000", []).unwrap();
        };
        advance();
        assert!(!server.reply(base, policy).allow(&a, 1, Origin::Store));
        policy.seed_minutes = 0;
        policy.inactive_minutes = 1;
        assert!(!server.reply(base, policy).allow(&a, 1, Origin::Store));
        policy.require_all = true;
        policy.seed_ratio = 2.;
        let mut sent = server.reply(base, policy);
        assert!(sent.allow(&a, 10, Origin::Store));
        sent.sent();
        assert!(server.reply(base, policy).allow(&a, 1, Origin::Store));
        advance();
        assert!(!server.reply(base, policy).allow(&a, 1, Origin::Store));
        assert!(server.reply(base, policy).allow(&b, 1, Origin::Store));
    }
}

impl Nova {
    pub fn seeding_limits(&self) -> Result<SeedingLimits, String> {
        Ok(self.torrent_settings()?.seeding_limits())
    }

    pub fn set_seeding_limits(&self, limits: SeedingLimits) -> Result<(), String> {
        limits.validate()?;
        let lock = crate::write_lock(&self.profile)?;
        let mut settings = crate::extensions::load(&self.profile)?;
        limits.apply(&mut settings.torrent);
        crate::extensions::save(&self.profile, &settings)?;
        drop(lock);
        self.bridge.seeder.lock().unwrap().take();
        Ok(())
    }
}

const REGISTER: &str = "INSERT OR IGNORE INTO seeds SELECT ?,?,?,0,online,online FROM clock WHERE id=1";
const FILE: &str = "native-seeding.sqlite";

fn open(profile: &Path) -> Result<Connection, String> {
    let path = profile.join(FILE);
    #[cfg(unix)]
    if !path.exists() {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::File::options().create(true).append(true).mode(0o600).open(&path).map_err(err)?;
    }
    let db = database::open(&path)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS clock(id INTEGER PRIMARY KEY, online INTEGER, stamp INTEGER);
        INSERT OR IGNORE INTO clock VALUES(1,0,0);
        CREATE TABLE IF NOT EXISTS migrated(realm TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS seeds(
            realm TEXT, root BLOB, size INTEGER, uploaded INTEGER, since INTEGER, last INTEGER,
            PRIMARY KEY(realm,root)) WITHOUT ROWID;",
    )
    .map_err(err)?;
    Ok(db)
}

fn realm<'a>(base: &'a Path, profile: &Path) -> &'a str {
    base.strip_prefix(profile).ok().and_then(Path::to_str).unwrap_or_default()
}

/// Enrol file contents only. An object store also holds indexes, proofs and other control data.
pub(crate) fn remember(base: &Path, items: impl IntoIterator<Item = (Hash, u64)>) -> Result<(), String> {
    let mut items = items.into_iter().filter(|(_, size)| *size > 0).peekable();
    if items.peek().is_none() {
        return Ok(());
    }
    let profile = access::profile(base);
    let scope = realm(base, profile);
    let mut db = open(profile)?;
    let tx = db.transaction().map_err(err)?;
    {
        let mut insert = tx.prepare(REGISTER).map_err(err)?;
        for (hash, size) in items {
            insert.execute(params![scope, hash, size as i64]).map_err(err)?;
        }
    }
    tx.commit().map_err(err)
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

/// All authenticated sessions share a counter. Overlapping servers on the same profile
/// advance the clock once, and the time between runs never counts towards a limit.
pub(crate) struct Session {
    db: Mutex<Connection>,
    started: i64,
}

impl Session {
    pub fn start(profile: &Path) -> Result<Self, String> {
        Ok(Self { db: Mutex::new(open(access::profile(profile))?), started: now() })
    }

    fn tick(&self, db: &Connection) -> rusqlite::Result<i64> {
        self.tick_at(db, now())
    }

    fn tick_at(&self, db: &Connection, stamp: i64) -> rusqlite::Result<i64> {
        db.query_row(
            "UPDATE clock SET online=online+max(0,?1-max(stamp,?2)),stamp=max(stamp,?1)
            WHERE id=1 RETURNING online",
            params![stamp, self.started],
            |row| row.get(0),
        )
    }

    pub fn checkpoint(&self) {
        let _ = self.tick(&self.db.lock().unwrap());
    }

    pub fn reply<'a>(&'a self, base: &'a Path, limits: SeedingLimits) -> Reply<'a> {
        Reply { session: self, scope: realm(base, access::profile(base)), limits, reserved: Vec::new() }
    }
}

/// Reserve before sending so simultaneous readers cannot all take the last range.
pub(crate) struct Reply<'a> {
    session: &'a Session,
    scope: &'a str,
    limits: SeedingLimits,
    reserved: Vec<(Hash, i64)>,
}

impl Reply<'_> {
    pub fn allow_fragment(&mut self, root: &Hash, offset: u64, size: u64) -> bool {
        self.allow(root, size.saturating_sub(offset).min(crate::files::RANGE_BYTES), Origin::Preserved(size))
    }

    pub fn allow(&mut self, root: &Hash, bytes: u64, origin: Origin) -> bool {
        self.reserve(root, bytes, origin).unwrap_or(false)
    }

    fn reserve(&mut self, root: &Hash, bytes: u64, origin: Origin) -> rusqlite::Result<bool> {
        let mut db = self.session.db.lock().unwrap();
        // Metadata requests are common. They never need the writer lock.
        if !db.prepare_cached("SELECT 1 FROM seeds WHERE realm=? AND root=?")?.exists(params![self.scope, root])? {
            let Origin::Preserved(size) = origin else { return Ok(true) };
            // A drive from an earlier release can be read before the first preservation pass.
            db.execute(REGISTER, params![self.scope, root, size as i64])?;
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let time = self.session.tick(&tx)?;
        let (size, sent, age, idle) = tx.query_row(
            "SELECT size,uploaded,?3-since,?3-last FROM seeds WHERE realm=?1 AND root=?2",
            params![self.scope, root, time],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, i64>(3)?)),
        )?;
        let allowed = !self.limits.reached(size as u64, sent as u64, age as u64, idle as u64);
        if allowed {
            tx.execute(
                "UPDATE seeds SET uploaded=uploaded+? WHERE realm=? AND root=?",
                params![bytes as i64, self.scope, root],
            )?;
        }
        tx.commit()?;
        if allowed {
            self.reserved.push((*root, bytes as i64));
        }
        Ok(allowed)
    }

    pub fn sent(mut self) {
        if self.reserved.is_empty() {
            return;
        }
        let db = self.session.db.lock().unwrap();
        if let Ok(time) = self.session.tick(&db) {
            for (root, _) in self.reserved.drain(..) {
                let _ = db.execute("UPDATE seeds SET last=? WHERE realm=? AND root=?", params![time, self.scope, root]);
            }
        }
        self.reserved.clear();
    }
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        if !self.reserved.is_empty() {
            let db = self.session.db.lock().unwrap();
            for (root, bytes) in &self.reserved {
                let _ = db.execute(
                    "UPDATE seeds SET uploaded=uploaded-? WHERE realm=? AND root=?",
                    params![bytes, self.scope, root],
                );
            }
        }
    }
}
