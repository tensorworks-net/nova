//! Register contents held before upload accounting was introduced. Only file
//! data belongs here, even though index metadata lives in the same store.
use super::{realm, remember, Session};
use crate::{
    access,
    files::{parse_hash, FileStore, Hash},
    index,
    protocol::err,
};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

fn read(path: &Path) -> Option<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
}

fn register_index(store: &FileStore, path: &Path) -> Result<(), String> {
    let db = index::open_ro(path)?;
    let base = store.base();
    let mut query = db.prepare("SELECT root FROM files WHERE root IS NOT NULL").map_err(err)?;
    let rows = query.query_map([], |row| row.get::<_, Hash>(0)).map_err(err)?;
    let held = rows.flatten().filter_map(|root| Some((root, store.size(&root).ok()??)));
    // Do not hold the upload counter's write lock while checking the filesystem.
    remember(base, held.collect::<Vec<_>>())?;
    let mut folders = db.prepare(&format!("{} WHERE files IS NOT NULL", crate::search::COLUMNS)).map_err(err)?;
    let mut reader = None;
    for row in folders.query_map([], index::file_row).map_err(err)? {
        let entry = row.map_err(err)?;
        if reader.is_none() {
            let mark = index::meta(path)?.encryption_mark()?;
            reader = Some(access::local_reader(base, mark.as_ref()));
        }
        let members = crate::folder::open(store, &mut store.clone(), reader.as_ref().unwrap(), &entry)?;
        let held = members.iter().filter_map(|m| {
            let root = Hash::try_from(m.root.as_deref()?.as_slice()).ok()?;
            Some((root, store.size(&root).ok()??))
        });
        remember(base, held.collect::<Vec<_>>())?;
    }
    Ok(())
}

impl Session {
    pub(super) fn migrated(&self, name: &str) -> Result<bool, String> {
        self.db
            .lock()
            .unwrap()
            .query_row("SELECT EXISTS(SELECT 1 FROM migrated WHERE realm=?)", [name], |r| r.get(0))
            .map_err(err)
    }

    pub(crate) fn migrate(&self, store: &FileStore) -> Result<(), String> {
        let base = store.base();
        let profile = access::profile(base);
        let name = realm(base, profile);
        if self.migrated(name)? {
            return Ok(());
        }
        let mut complete = true;
        for (_, path) in index::local_indexes(base) {
            // A locked or damaged index need not prevent other indexes from being served.
            if register_index(store, &path).is_err() {
                complete = false;
            }
        }
        let mut items = vec![];
        if let Some(db) = read(&profile.join("transfers.sqlite")) {
            if let Ok(mut stmt) = db.prepare("SELECT key FROM saved_files") {
                for key in stmt.query_map([], |r| r.get::<_, String>(0)).map_err(err)?.flatten() {
                    let Some(root) = key.split(':').nth(2).and_then(parse_hash) else { continue };
                    if let Some(size) = store.size(&root).ok().flatten() {
                        items.push((root, size));
                    }
                }
            }
        }
        for (path, sql) in [
            (crate::torrent::ledger::path(base), "SELECT root,size FROM files"),
            (base.join("pinned-blocks.sqlite"), "SELECT DISTINCT address,size FROM parts"),
        ] {
            let Some(db) = read(&path) else { continue };
            let Ok(mut stmt) = db.prepare(sql) else { continue };
            items.extend(
                stmt.query_map([], |r| Ok((r.get::<_, Hash>(0)?, r.get::<_, i64>(1)? as u64))).map_err(err)?.flatten(),
            );
        }
        remember(base, items)?;
        if complete {
            self.db.lock().unwrap().execute("INSERT OR IGNORE INTO migrated VALUES(?)", [name]).map_err(err)?;
        }
        Ok(())
    }
}
