mod edit;
pub(crate) use edit::migrate_partial;
pub use edit::{TransferChange, TransferTarget};

use crate::{
    access::Reader,
    entry::Source,
    extensions,
    files::Hash,
    index,
    lanes::{Event, Lanes},
    parse_hash,
    queue::{Patience, Queued},
    torrent, BlockMap, DownloadLocation, FetchOutcome, FileEntry, Hit, Nova, BITTORRENT,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
pub use tokio_util::sync::CancellationToken as DownloadCancel;

pub const DOWNLOAD_CANCELLED: &str = "Download cancelled";
const DAMAGED: &str = "The stored file failed verification.";
/// A transfer waiting for a peer to supply verified data.
pub const WAITING: &str = "Waiting for peers";

pub(crate) fn check_cancel(cancel: &DownloadCancel) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err(DOWNLOAD_CANCELLED.into());
    }
    Ok(())
}

impl FileEntry {
    pub fn download_key(&self, index: &str) -> String {
        if let Some(path) = &self.path {
            return FileEntry { path: None, ..self.clone() }.download_key(index) + ":" + path;
        }
        if let Some(root) = self.root.as_ref().or(self.files.as_ref().map(|f| &f.root)) {
            format!("{index}:{}:{root}", self.id)
        } else {
            let source = self.source.as_ref().unwrap_or(&serde_json::Value::Null);
            format!("{index}:{}:{}:{}", self.id, source["infohash"], source["file"])
        }
    }
}

/// The folder download that a file was part of.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FolderTransfer {
    pub id: i64,
    pub name: String,
    pub path: PathBuf,
    /// The size of the chosen files, and how much of it was there before this download.
    pub size: u64,
    pub kept: u64,
    /// The file's path in the folder.
    pub file: String,
}

#[derive(Clone, Serialize)]
pub struct Transfer {
    pub name: String,
    /// Permanent ID of an index transfer, never a private invite.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_id: Option<String>,
    pub via: String,
    pub size: u64,
    pub finished: u64,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<FolderTransfer>,
    #[serde(skip)]
    pub blocks: Option<BlockMap>,
    /// What was downloaded, as it was listed then. A file of a folder has the whole folder.
    #[serde(skip)]
    pub entry: Option<Hit>,
}

/// A finished transfer by its row, or a folder download by its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Past {
    File(i64),
    Folder(i64),
}

/// The files of a folder download taken together.
#[derive(Clone, Debug, PartialEq)]
pub struct PastFolder {
    pub folder: FolderTransfer,
    pub done: u64,
    pub failed: u64,
    pub cancelled: bool,
    pub via: Vec<String>,
    pub finished: u64,
    pub entry: Option<Hit>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FolderProgress {
    pub id: i64,
    pub name: String,
    pub file: String,
    pub done: u64,
    pub total: u64,
    /// Files that arrive at the same time as this one: their path, how much is there, and their size.
    pub beside: Vec<(String, u64, u64)>,
}

/// What a download does next.
pub struct Turn {
    /// One of the pending files.
    pub file: usize,
    /// A child of the download's token. Cancelling it yields the file back to the scheduler.
    pub cancel: DownloadCancel,
    /// The files that may be downloaded at the same time, or none for all that are pending.
    pub beside: Option<Arc<HashSet<usize>>>,
}

impl Turn {
    pub fn new(file: usize, cancel: DownloadCancel) -> Self {
        Self { file, cancel, beside: None }
    }
}

#[derive(Clone)]
pub struct Progress {
    pub name: String,
    pub via: &'static str,
    pub done: u64,
    pub total: u64,
    pub position: usize,
    pub count: usize,
    pub folder: Option<FolderProgress>,
    pub blocks: Option<BlockMap>,
}

struct Retrieved {
    root: Hash,
    path: PathBuf,
    partial: bool,
    // Keep the shared file reserved through placement and registration.
    _claim: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Nova {
    pub fn default_downloads_dir(&self) -> PathBuf {
        dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|d| d.join("Downloads")))
            .unwrap_or_else(|| self.profile.join("downloads"))
    }

    pub fn downloads_dir(&self) -> Result<PathBuf, String> {
        match extensions::load(&self.profile)?.download_folder {
            Some(path) if !path.is_absolute() => Err("The download folder must be an absolute path.".into()),
            Some(path) => Ok(path),
            None => Ok(self.default_downloads_dir()),
        }
    }

    pub fn download_locations(&self) -> Result<Vec<DownloadLocation>, String> {
        let settings = extensions::load(&self.profile)?;
        let first = DownloadLocation {
            path: settings.download_folder.unwrap_or_else(|| self.default_downloads_dir()),
            alias: settings.download_alias,
        };
        Ok(std::iter::once(first).chain(settings.other_download_locations).collect())
    }

    pub fn set_downloads_dir(&self, folder: Option<&Path>) -> Result<(), String> {
        let path = folder.map(Path::to_owned).unwrap_or_else(|| self.default_downloads_dir());
        let mut locations = self.download_locations()?;
        if let Some(index) = locations.iter().position(|item| item.path == path) {
            locations.swap(0, index);
        } else {
            locations[0] = DownloadLocation { path, alias: String::new() };
        }
        self.set_download_locations(&locations)
    }

    pub fn set_download_locations(&self, locations: &[DownloadLocation]) -> Result<(), String> {
        self.set_locations(locations, None, &[])
    }

    pub fn set_locations(
        &self,
        locations: &[DownloadLocation],
        preservation: Option<&[crate::replication::PreservationLocation]>,
        forget_offline: &[PathBuf],
    ) -> Result<(), String> {
        let (default, others) = locations.split_first().ok_or("Keep at least one download location.")?;
        let mut paths = std::collections::HashSet::new();
        let mut labels = std::collections::HashSet::new();
        for location in locations {
            let path = &location.path;
            if !path.is_absolute() || path.to_str().is_none() || path.to_string_lossy().contains(char::is_control) {
                return Err("Choose a folder or enter a full Unicode path.".into());
            }
            // Their drives usually do not tell upper from lower case.
            #[cfg(any(windows, target_os = "macos"))]
            let key = PathBuf::from(path.to_string_lossy().to_lowercase());
            #[cfg(not(any(windows, target_os = "macos")))]
            let key = path;
            if !paths.insert(key) {
                return Err(format!("{} is already in the list.", path.display()));
            }
            if location.alias.contains(char::is_control) || !labels.insert(location.label()) {
                return Err("Choose a distinct, single-line alias for each location.".into());
            }
        }
        let previous = self.download_locations()?;
        let system = self.default_downloads_dir();
        for (i, location) in locations.iter().enumerate() {
            let path = &location.path;
            let unchanged = if i == 0 {
                *path == previous[0].path || *path == system
            } else {
                previous.iter().any(|item| item.path == *path)
            };
            if unchanged {
                continue;
            }
            fs::create_dir_all(path)
                .and_then(|_| tempfile::NamedTempFile::new_in(path))
                .map_err(|e| format!("Cannot save downloads in {}. {e}", path.display()))?;
        }
        let commit = |stores| {
            let _lock = crate::write_lock(&self.profile)?;
            let mut settings = extensions::load(&self.profile)?;
            if let Some(stores) = stores {
                settings.preservation_locations = stores;
            }
            settings.download_folder = (default.path != system).then(|| default.path.clone());
            settings.download_alias = default.alias.trim().to_owned();
            settings.other_download_locations = others.to_vec();
            for item in &mut settings.other_download_locations {
                item.alias = item.alias.trim().to_owned();
            }
            extensions::save(&self.profile, &settings)
        };
        match preservation {
            Some(locations) => crate::moving::Moving::unseen(|moving| {
                let commit = |stores| commit(Some(stores));
                crate::replication::configure(&self.profile, locations, forget_offline, moving, commit)
            }),
            None => commit(None),
        }
    }

    pub(crate) fn history_db(&self) -> Result<Connection, String> {
        let mut db = crate::database::open(&self.profile.join("transfers.sqlite"))?;
        // A foreground read can race the desktop's page preloader on first open.
        // Take the write lock before reading the schema for any DDL.
        let initialized = db
            .query_row(
                "SELECT count(*) = 8 FROM sqlite_master WHERE name IN
                 ('history','download_blocks','saved_files','forget_blocks','folders','queue','transfer_outputs','torrent_partials')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(crate::protocol::err)?;
        if !initialized {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                CREATE TABLE IF NOT EXISTS history (
                    name TEXT, via TEXT, size INTEGER, finished INTEGER, path TEXT, error TEXT
                );
                CREATE TABLE IF NOT EXISTS download_blocks (
                    transfer INTEGER PRIMARY KEY, id INTEGER, unit INTEGER, total INTEGER, saved INTEGER
                );
                CREATE TABLE IF NOT EXISTS saved_files (
                    key TEXT PRIMARY KEY, path TEXT NOT NULL
                ) WITHOUT ROWID;
                CREATE TRIGGER IF NOT EXISTS forget_blocks AFTER DELETE ON history BEGIN
                    DELETE FROM download_blocks WHERE transfer = OLD.rowid;
                END;
                CREATE TABLE IF NOT EXISTS transfer_outputs (
                    transfer INTEGER PRIMARY KEY, job INTEGER NOT NULL, digest TEXT
                );
                CREATE INDEX IF NOT EXISTS output_job ON transfer_outputs(job);
                CREATE TRIGGER IF NOT EXISTS forget_output AFTER DELETE ON history BEGIN
                    DELETE FROM transfer_outputs WHERE transfer = OLD.rowid;
                END;
                CREATE TABLE IF NOT EXISTS folders (
                    id INTEGER PRIMARY KEY, name TEXT, path TEXT, size INTEGER, kept INTEGER, last INTEGER
                );
                CREATE TABLE IF NOT EXISTS torrent_partials (
                    hash BLOB NOT NULL, number INTEGER NOT NULL, job INTEGER NOT NULL,
                    base TEXT NOT NULL, relative TEXT NOT NULL, identity TEXT NOT NULL, PRIMARY KEY(hash,number)
                ) WITHOUT ROWID;
                CREATE INDEX IF NOT EXISTS partial_job ON torrent_partials(job);
                CREATE TABLE IF NOT EXISTS queue (
                    id INTEGER NOT NULL UNIQUE, entry TEXT NOT NULL, paths TEXT NOT NULL, folder TEXT, state TEXT NOT NULL
                );
                COMMIT;",
            )
            .map_err(crate::protocol::err)?;
        }
        group_history(&mut db).map_err(|e| e.to_string())?;
        name_entries(&mut db).map_err(|e| e.to_string())?;
        keep_more(&db).map_err(|e| e.to_string())?;
        Ok(db)
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        name: &str,
        via: &str,
        size: u64,
        saved: Result<Option<&Path>, &String>,
        from: Option<(&FileEntry, &Hit, i64, Option<Hash>)>,
        folder: Option<&FolderTransfer>,
        blocks: Option<&BlockMap>,
    ) {
        let (saved_file, error) = (saved.ok().flatten(), saved.err());
        let key = from.map(|(file, hit, ..)| file.download_key(&hit.index_id));
        let entry = from.and_then(|(_, hit, ..)| serde_json::to_string(hit).ok());
        // A history error must not trigger a second transfer.
        if let Err(e) = self.history_db().and_then(|mut db| {
            let tx = db.transaction().map_err(crate::protocol::err)?;
            let path = saved_file.map(|p| std::path::absolute(p).unwrap_or_else(|_| p.to_owned()));
            if let (Some(key), Some(path)) = (&key, &path) {
                tx.execute("INSERT OR REPLACE INTO saved_files VALUES (?,?)", params![key, path.to_string_lossy()])
                    .map_err(crate::protocol::err)?;
            }
            tx.execute(
                "INSERT INTO history (name,via,size,finished,path,error,folder,file,key,entry)
                VALUES (?,?,?,?,?,?,?,?,?,?)",
                params![
                    name,
                    via,
                    size as i64,
                    index::now_secs() as i64,
                    path.as_ref().map(|p| p.to_string_lossy()),
                    error,
                    folder.map(|f| f.id),
                    folder.map(|f| &f.file),
                    key,
                    entry.as_ref().filter(|_| folder.is_none())
                ],
            )
            .map_err(|e| e.to_string())?;
            let row = tx.last_insert_rowid();
            // A cancellation can race the final save. Identify the exact attempt, even
            // when the same entry was downloaded before or to a different directory.
            if let Some((_, _, job, digest)) = from {
                tx.execute(
                    "INSERT INTO transfer_outputs(transfer,job,digest) VALUES (?,?,?)",
                    params![row, job, digest.map(hex::encode)],
                )
                .map_err(crate::protocol::err)?;
            }
            if let Some(f) = folder {
                let path = std::path::absolute(&f.path).unwrap_or_else(|_| f.path.clone());
                tx.execute(
                    "INSERT INTO folders (id,name,path,size,kept,last,key,entry) VALUES (?,?,?,?,?,?,?,?)
                    ON CONFLICT (id) DO UPDATE SET last=excluded.last",
                    params![
                        f.id,
                        f.name,
                        path.to_string_lossy(),
                        f.size as i64,
                        f.kept as i64,
                        row,
                        from.map(|(_, hit, ..)| hit.file.download_key(&hit.index_id)),
                        entry
                    ],
                )
                .map_err(crate::protocol::err)?;
            }
            if let Some(b) = blocks {
                let saved = if error.is_none() { b.total } else { b.saved };
                tx.execute(
                    "INSERT INTO download_blocks VALUES (?,?,?,?,?)",
                    params![row, b.id, b.unit as i64, b.total as i64, saved as i64],
                )
                .map_err(crate::protocol::err)?;
            }
            tx.commit().map_err(crate::protocol::err)
        }) {
            eprintln!("Transfer history: {e}");
        }
    }

    fn remember_saved(&self, key: &str, path: &Path) {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let save = |db: Connection| {
            db.execute("INSERT OR REPLACE INTO saved_files VALUES (?,?)", params![key, path.to_string_lossy()])
                .map_err(crate::protocol::err)
        };
        if let Err(e) = self.history_db().and_then(save) {
            eprintln!("Transfer history: {e}");
        }
    }

    pub fn download_paths(&self, hits: &[Hit]) -> Result<Vec<Option<PathBuf>>, String> {
        if hits.is_empty() || !self.profile.join("transfers.sqlite").exists() {
            return Ok(vec![None; hits.len()]);
        }
        let db = self.history_db()?;
        let mut find = db.prepare("SELECT path FROM saved_files WHERE key=?").map_err(crate::protocol::err)?;
        hits.iter()
            .map(|hit| {
                let key = hit.file.download_key(&hit.index_id);
                let path =
                    find.query_row([key], |row| row.get::<_, String>(0)).optional().map_err(crate::protocol::err)?;
                let file = &hit.file;
                Ok(path.map(PathBuf::from).filter(|p| {
                    p.metadata().is_ok_and(|m| {
                        if file.is_folder() {
                            m.is_dir()
                        } else {
                            m.is_file() && m.len() == file.size
                        }
                    })
                }))
            })
            .collect()
    }

    /// Saved members in one transfer destination. The most recent copy of a
    /// member can be elsewhere, so also check earlier successful saves.
    pub fn folder_download_paths(
        &self,
        hit: &Hit,
        members: &[crate::FolderFile],
        folder: &Path,
    ) -> Result<Vec<Option<PathBuf>>, String> {
        let db = self.history_db()?;
        Self::member_paths(&db, hit, members, folder).map_err(crate::protocol::err)
    }

    fn member_paths(
        db: &Connection,
        hit: &Hit,
        members: &[crate::FolderFile],
        folder: &Path,
    ) -> rusqlite::Result<Vec<Option<PathBuf>>> {
        let mut paths = db.prepare_cached(
            "SELECT path FROM saved_files WHERE key=?1
             UNION ALL SELECT path FROM history WHERE key=?1 AND error IS NULL AND path IS NOT NULL",
        )?;
        members
            .iter()
            .map(|member| {
                let file = hit.file.member(member);
                let parent = folder.join(member_folder(&file));
                let mut rows = paths.query([file.download_key(&hit.index_id)])?;
                while let Some(row) = rows.next()? {
                    let path = PathBuf::from(row.get::<_, String>(0)?);
                    if path.parent() == Some(parent.as_path())
                        && path.metadata().is_ok_and(|m| m.is_file() && m.len() == file.size)
                    {
                        return Ok(Some(path));
                    }
                }
                Ok(None)
            })
            .collect()
    }

    /// An interrupted full-folder job can finish in later, separate jobs.
    /// Read only cached metadata here. Opening Transfers must never fetch a list from peers.
    fn saved_folder_bytes(&self, db: &Connection, hit: &Hit, folder: &Path) -> Option<u64> {
        let node = self.of(&hit.index_id);
        let reader =
            if hit.file.files.as_ref()?.plain.is_some() { node.record_reader(hit).ok()? } else { Reader::Plain };
        let members = crate::folder::open(&node.files, &mut node.files.clone(), &reader, &hit.file).ok()?;
        let paths = Self::member_paths(db, hit, &members, folder).ok()?;
        Some(members.iter().zip(paths).filter_map(|(file, path)| path.map(|_| file.size)).sum())
    }

    pub fn history(&self) -> Result<Vec<Transfer>, String> {
        let db = self.history_db()?;
        let mut stmt = db.prepare(&format!("{TRANSFERS} ORDER BY h.rowid DESC")).map_err(crate::protocol::err)?;
        let rows = stmt.query_map([], transfer).map_err(crate::protocol::err)?;
        rows.collect::<Result<_, _>>().map_err(crate::protocol::err)
    }

    /// All finished transfers, newest first, with the files of one folder download as one.
    pub fn history_order(&self) -> Result<Vec<Past>, String> {
        let db = self.history_db()?;
        let mut stmt = db
            .prepare(
                "SELECT rowid,NULL FROM history WHERE folder IS NULL OR folder NOT IN (SELECT id FROM folders)
                UNION ALL SELECT last,id FROM folders ORDER BY 1 DESC",
            )
            .map_err(crate::protocol::err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(match r.get(1)? {
                    Some(folder) => Past::Folder(folder),
                    None => Past::File(r.get(0)?),
                })
            })
            .map_err(crate::protocol::err)?;
        rows.collect::<Result<_, _>>().map_err(crate::protocol::err)
    }

    /// The files of a folder download, in the order they arrived.
    pub fn history_members(&self, folder: i64) -> Result<Vec<i64>, String> {
        let db = self.history_db()?;
        let mut stmt =
            db.prepare("SELECT rowid FROM history WHERE folder=? ORDER BY rowid").map_err(crate::protocol::err)?;
        let rows = stmt.query_map([folder], |r| r.get(0)).map_err(crate::protocol::err)?;
        rows.collect::<Result<_, _>>().map_err(crate::protocol::err)
    }

    /// Read transfers from [`Nova::history_order`] and [`Nova::history_members`]. Those that were cleared are missing.
    pub fn history_entries(&self, entries: &[Past]) -> Result<Vec<Option<Result<Transfer, PastFolder>>>, String> {
        let db = self.history_db()?;
        let read = || -> rusqlite::Result<_> {
            let mut files = db.prepare(&format!("{TRANSFERS} WHERE h.rowid=?"))?;
            let mut folders = db.prepare(
                "SELECT f.name,f.path,f.size,f.kept,h.finished,f.entry,EXISTS(SELECT 1 FROM queue WHERE id=f.id) FROM folders f
                LEFT JOIN history h ON h.rowid=f.last WHERE f.id=?",
            )?;
            let mut totals = db.prepare(
                "SELECT total(size) FILTER (WHERE error IS NULL), count(error), count(*) FILTER (WHERE error=?2)
                FROM history WHERE folder=?1",
            )?;
            let mut vias = db.prepare("SELECT via FROM history WHERE folder=? GROUP BY via ORDER BY min(rowid)")?;
            let mut out = vec![];
            for entry in entries {
                let id = match *entry {
                    Past::File(row) => {
                        out.push(files.query_row([row], transfer).optional()?.map(Ok));
                        continue;
                    }
                    Past::Folder(id) => id,
                };
                let folder = folders
                    .query_row([id], |r| {
                        let folder = FolderTransfer {
                            id,
                            name: r.get(0)?,
                            path: r.get::<_, String>(1)?.into(),
                            size: r.get::<_, i64>(2)?.max(0) as u64,
                            kept: r.get::<_, i64>(3)?.max(0) as u64,
                            file: String::new(),
                        };
                        Ok((
                            folder,
                            r.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64,
                            read_entry(r.get(5)?),
                            r.get::<_, bool>(6)?,
                        ))
                    })
                    .optional()?;
                let Some((folder, finished, entry, queued)) = folder else {
                    out.push(None);
                    continue;
                };
                let (done, failed, cancelled) = totals.query_row(params![id, DOWNLOAD_CANCELLED], |r| {
                    Ok((r.get::<_, f64>(0)? as u64, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? > 0))
                })?;
                let via = vias.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>()?;
                let mut done = folder.kept.saturating_add(done).min(folder.size);
                if !queued && failed == 0 && done < folder.size {
                    // A selective job has its own byte total. Other files do not count toward it.
                    if let Some(hit) = entry.as_ref().filter(|hit| hit.file.size == folder.size) {
                        if let Some(saved) = self.saved_folder_bytes(&db, hit, &folder.path) {
                            done = saved;
                        }
                    }
                }
                out.push(Some(Err(PastFolder { folder, done, failed, cancelled, via, finished, entry })));
            }
            Ok(out)
        };
        read().map_err(crate::protocol::err)
    }

    /// The last transfer of each of these entries, if the history has one.
    pub fn last_transfers(&self, hits: &[Hit]) -> Result<Vec<Option<Result<Transfer, PastFolder>>>, String> {
        if hits.is_empty() || !self.profile.join("transfers.sqlite").exists() {
            return Ok(hits.iter().map(|_| None).collect());
        }
        let db = self.history_db()?;
        let read = || -> rusqlite::Result<Vec<Option<Past>>> {
            let mut file = db.prepare("SELECT max(rowid) FROM history WHERE key=?")?;
            let mut folder = db.prepare("SELECT id FROM folders WHERE key=? ORDER BY last DESC LIMIT 1")?;
            let find = |hit: &Hit| {
                let key = hit.file.download_key(&hit.index_id);
                Ok(if hit.file.is_folder() {
                    folder.query_row([key], |r| r.get(0)).optional()?.map(Past::Folder)
                } else {
                    file.query_row([key], |r| r.get::<_, Option<i64>>(0))?.map(Past::File)
                })
            };
            hits.iter().map(find).collect()
        };
        let past = read().map_err(crate::protocol::err)?;
        let mut found = self.history_entries(&past.iter().flatten().copied().collect::<Vec<_>>())?.into_iter();
        Ok(past.into_iter().map(|p| p.and_then(|_| found.next().flatten())).collect())
    }

    /// Look up what older transfers downloaded, as the history did not say so at first.
    pub fn complete_history(&self) -> Result<(), String> {
        if !self.profile.join("transfers.sqlite").exists() {
            return Ok(());
        }
        let db = self.history_db()?;
        let read = |sql: &str| -> rusqlite::Result<Vec<(i64, String, String)>> {
            db.prepare(sql)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
        };
        let files = "SELECT rowid,name,key FROM history WHERE via != 'Index' AND entry IS NULL AND folder IS NULL AND key IS NOT NULL";
        let folders = "SELECT f.id,f.name,h.key FROM folders f JOIN history h ON h.folder=f.id
            WHERE f.entry IS NULL AND h.key IS NOT NULL GROUP BY f.id";
        for (table, row, sql) in [("history", "rowid", files), ("folders", "id", folders)] {
            for (id, name, key) in read(sql).map_err(crate::protocol::err)? {
                let mut parts = key.split(':');
                let Some((index, file)) = parts.next().zip(parts.next().and_then(|id| id.parse().ok())) else {
                    continue;
                };
                // An entry that was changed or removed since then stays unknown.
                let Ok(Some(hit)) = self.stored_file(index, file) else { continue };
                let whole = hit.file.download_key(index);
                let same = if hit.file.is_folder() {
                    table == "folders" && safe_file_name(&hit.file.name) == safe_file_name(&name)
                } else {
                    whole == key
                };
                if same {
                    let entry = serde_json::to_string(&hit).map_err(crate::protocol::err)?;
                    db.execute(&format!("UPDATE {table} SET key=?,entry=? WHERE {row}=?"), params![whole, entry, id])
                        .map_err(crate::protocol::err)?;
                }
            }
        }
        Ok(())
    }

    /// Forget finished transfers, except the files of these folders and those in the queue, which are still downloading.
    pub fn clear_history(&self, running: &[i64]) -> Result<(), String> {
        let ids = running.iter().map(i64::to_string).chain(["-1".into()]).collect::<Vec<_>>().join("),(");
        self.history_db()?
            .execute_batch(&format!(
                "DELETE FROM history WHERE folder IS NULL OR folder NOT IN (SELECT id FROM queue UNION VALUES ({ids}));
                DELETE FROM folders WHERE id NOT IN (SELECT id FROM queue UNION VALUES ({ids}));"
            ))
            .map_err(|e| e.to_string())
    }

    pub fn fetch_light(&self, version: &str, approved: Option<&str>) -> Result<FetchOutcome, String> {
        self.fetch_with(version, crate::SignerPolicy::Publisher(approved), true, |_, _| {})
    }

    pub fn fetch(
        &self,
        version: &str,
        approved: Option<&str>,
        report: impl FnMut(u64, u64),
    ) -> Result<FetchOutcome, String> {
        self.fetch_with(version, crate::SignerPolicy::Publisher(approved), false, report)
    }

    /// Follow this index or invite without adding its signer to the trusted publisher list.
    pub fn follow_index(
        &self,
        version: &str,
        light: bool,
        report: impl FnMut(u64, u64),
    ) -> Result<crate::RemoteIndex, String> {
        self.fetch_with(version, crate::SignerPolicy::IndexOnly, light, report)?.into_index()
    }

    fn fetch_with(
        &self,
        version: &str,
        policy: crate::SignerPolicy<'_>,
        light: bool,
        report: impl FnMut(u64, u64),
    ) -> Result<FetchOutcome, String> {
        let result = self
            .with_invite(version, |node, version, key| node.fetch_version(version, key, policy, light, false, report));
        if light {
            return result;
        }
        match &result {
            Ok(FetchOutcome::Done { index }) => {
                // The history key identifies the thing that was downloaded.
                // An index has no path and no corresponding saved file.
                if let Err(e) = self.history_db().and_then(|db| {
                    db.execute(
                        "INSERT INTO history(name,via,size,finished,key) VALUES (?, 'Index', ?, ?, ?)",
                        params![index.name, index.file_count as i64, index::now_secs() as i64, index.index_id],
                    )
                    .map_err(crate::protocol::err)
                }) {
                    eprintln!("Transfer history: {e}");
                }
            }
            Err(e) => {
                // Invites contain secrets. Record only the version.
                let label = crate::access::Invite::parse(version).map(|i| hex::encode(i.version));
                self.record(label.as_deref().unwrap_or("Index"), "Index", 0, Err(e), None, None, None)
            }
            _ => {}
        }
        result
    }

    /// Pin the selected version across concurrent syncs. Paths choose files or
    /// subfolders of a folder. No paths means everything.
    pub fn download(
        &self,
        hit: &Hit,
        paths: &[String],
        destination: Option<&Path>,
        progress: impl FnMut(Progress) + Send,
    ) -> Result<Vec<PathBuf>, String> {
        self.download_cancellable(hit, paths, destination, &DownloadCancel::new(), progress, |_, _| {})
    }

    pub fn download_cancellable(
        &self,
        hit: &Hit,
        only: &[String],
        destination: Option<&Path>,
        cancel: &DownloadCancel,
        progress: impl FnMut(Progress) + Send,
        saved: impl FnMut(&FileEntry, &Path),
    ) -> Result<Vec<PathBuf>, String> {
        self.download_scheduled(
            hit,
            only,
            destination,
            cancel,
            |_, pending| Ok(Turn::new(*pending.first().unwrap(), cancel.clone())),
            progress,
            saved,
        )
    }

    /// Choose the next pending file before each attempt. Cancelling the parent token ends the entire download.
    #[allow(clippy::too_many_arguments)]
    pub fn download_scheduled(
        &self,
        hit: &Hit,
        only: &[String],
        destination: Option<&Path>,
        cancel: &DownloadCancel,
        choose: impl FnMut(&[FileEntry], &BTreeSet<usize>) -> Result<Turn, String>,
        progress: impl FnMut(Progress) + Send,
        saved: impl FnMut(&FileEntry, &Path),
    ) -> Result<Vec<PathBuf>, String> {
        self.download_queued(&Queued::new(hit, only, destination), cancel, choose, progress, saved)
    }

    /// Start or go on with a download as [`Nova::download_scheduled`] does.
    pub fn download_queued(
        &self,
        item: &Queued,
        cancel: &DownloadCancel,
        choose: impl FnMut(&[FileEntry], &BTreeSet<usize>) -> Result<Turn, String>,
        progress: impl FnMut(Progress) + Send,
        saved: impl FnMut(&FileEntry, &Path),
    ) -> Result<Vec<PathBuf>, String> {
        self.download_queued_with_retry(item, cancel, false, choose, progress, saved)
    }

    /// Keep interactive downloads open while waiting for missing blocks. Cancellation
    /// and scheduler interruptions still release the transfer and its partial file.
    pub fn download_queued_with_retry(
        &self,
        item: &Queued,
        cancel: &DownloadCancel,
        wait_for_peers: bool,
        mut choose: impl FnMut(&[FileEntry], &BTreeSet<usize>) -> Result<Turn, String>,
        mut progress: impl FnMut(Progress) + Send,
        mut saved: impl FnMut(&FileEntry, &Path),
    ) -> Result<Vec<PathBuf>, String> {
        let Queued { hit, only, folder: destination, .. } = item;
        check_cancel(cancel)?;
        let node = self.of(&hit.index_id);
        let dir = match destination {
            Some(path) => path.to_path_buf(),
            None => self.downloads_dir()?,
        };
        let mut root = PathBuf::new();
        let mut kept = vec![];
        let mut patience = item.resumed.then(Patience::default);
        let rows = if hit.file.is_folder() {
            let mut files = self.folder_files(hit)?;
            if !only.is_empty() {
                crate::folder::choose(&mut files, only, &hit.file.name)?;
            }
            root.push(safe_file_name(&hit.file.name));
            let rows: Vec<_> = files.iter().map(|f| hit.file.member(f)).collect();
            let hits: Vec<_> = rows.iter().map(|file| Hit { file: file.clone(), ..hit.clone() }).collect();
            kept = self.download_paths(&hits)?;
            if item.resumed {
                self.forget_failures(item.id)?;
            }
            rows
        } else if only.is_empty() {
            if item.resumed {
                // It was saved just before Nova ended.
                kept = self.download_paths(std::slice::from_ref(hit))?;
            }
            vec![hit.file.clone()]
        } else {
            return Err(format!("{} is not a folder", hit.file.name));
        };
        let reader = if rows.iter().any(|f| f.plain.is_some()) { node.record_reader(hit)? } else { Reader::Plain };
        // Resume a folder without a second copy of finished files.
        let kept: Vec<_> = rows
            .iter()
            .zip(kept.into_iter().chain(std::iter::repeat(None)))
            .map(|(file, path)| path.filter(|p| p.parent() == Some(&dir.join(&root).join(member_folder(file)))))
            .collect();
        let sum = |all: bool| {
            let sizes = rows.iter().zip(&kept).filter(|(_, path)| all || path.is_some()).map(|(f, _)| f.size);
            sizes.fold(0u64, u64::saturating_add)
        };
        let group = hit.file.is_folder().then(|| FolderTransfer {
            id: item.id,
            name: hit.file.name.clone(),
            path: dir.join(&root),
            size: sum(true),
            kept: sum(false),
            file: String::new(),
        });
        let mut finished = group.as_ref().map_or(0, |g| g.kept);
        let mut paths = Vec::new();
        let mut failures = Vec::new();
        let mut batch = None;
        let mut pending: BTreeSet<_> = (0..rows.len()).collect();
        let mut ids = HashMap::new();
        let shoal = Shoal::default();
        let mut small = SmallFiles::new(&node, hit);
        // Each file is noted down on its own, which is slow without these.
        let _open = (rows.len() > 1).then(|| {
            let torrent = hit.file.source.is_some();
            let bridge = torrent.then(|| [torrent::ledger::open(&self.profile), crate::pins::open(&node.dir)]);
            (self.history_db(), bridge)
        });
        while !pending.is_empty() {
            check_cancel(cancel)?;
            let Turn { file: i, cancel: attempt, beside } = choose(&rows, &pending)?;
            check_cancel(cancel)?;
            // Files that arrived in the meantime go first, as that takes no time.
            let i = shoal.next(&pending).unwrap_or(i);
            if !pending.remove(&i) {
                return Err("The selected file is not pending.".into());
            }
            let file = &rows[i];
            let folder = root.join(member_folder(file));
            if let Some(path) = &kept[i] {
                saved(file, path);
                paths.push(path.clone());
                continue;
            }
            let group = group
                .as_ref()
                .map(|g| FolderTransfer { file: file.path.clone().unwrap_or_else(|| file.name.clone()), ..g.clone() });
            let mut via = if file.root.is_some() { "Nova" } else { "BitTorrent" };
            let id = *ids.entry(i).or_insert_with(|| rand::random::<i64>() & i64::MAX);
            let mut last: Option<BlockMap> = None;
            let mut reached = 0;
            let mut report = |source: &'static str, mut done, mut blocks: Option<BlockMap>| {
                via = source;
                if source == WAITING && blocks.is_none() {
                    (done, blocks) = (reached, last.clone());
                }
                reached = done;
                if let Some(b) = &mut blocks {
                    b.id = id;
                    if !b.torrent && last.as_ref().is_some_and(|prev| prev.saved != b.saved) {
                        last = blocks;
                        return;
                    }
                }
                last = blocks.clone();
                let (others, beside) = shoal.beside(i, &rows);
                progress(Progress {
                    name: file.name.clone(),
                    via,
                    done,
                    total: file.size,
                    position: rows.len() - pending.len(),
                    count: rows.len(),
                    folder: group.as_ref().map(|g| FolderProgress {
                        id: g.id,
                        name: g.name.clone(),
                        file: g.file.clone(),
                        done: finished + others + done.min(file.size),
                        total: g.size,
                        beside,
                    }),
                    blocks,
                });
            };
            let version = hit.version.as_deref().and_then(parse_hash);
            let party = Party {
                wait_for_peers,
                destination: &dir,
                root: &root,
                job: item.id,
                shoal: &shoal,
                row: i,
                rows: &rows,
                kept: &kept,
                pending: &pending,
                beside,
            };
            small.fetch(&party, &attempt);
            let stored = match node.retrieve(file, version, &mut batch, &party, &attempt, &mut report) {
                Ok(None) => {
                    pending.insert(i);
                    continue;
                }
                Ok(Some(stored)) => Ok(stored),
                Err(_) if patience.is_some() && !attempt.is_cancelled() => {
                    report(WAITING, 0, None);
                    if !patience.as_mut().unwrap().wait(|| !node.addresses().is_empty(), &attempt) {
                        patience = None;
                    }
                    pending.insert(i);
                    continue;
                }
                Err(e) => Err(e),
            };
            let mut digest = None;
            let result = stored
                .and_then(|stored| {
                    let hash = stored.root;
                    digest = Some(file.plain.as_deref().and_then(parse_hash).unwrap_or(hash));
                    crate::seeding::remember(&node.dir, [(hash, file.size)])?;
                    let path = place_download(&dir, &folder, file, &reader, &stored, &attempt)?;
                    if file.plain.is_none() {
                        node.files.track(&hash, &path).map_err(crate::protocol::err)?;
                        node.keep_torrent_file(file, &hash, &batch);
                    } else if stored.partial {
                        // Only ciphertext may back this root. Retain it on the
                        // selected volume, separate from the decrypted output.
                        use crate::protocol::err;
                        let base = std::path::absolute(&dir).map_err(err)?;
                        let seeds = crate::files::FileStore::published_in(&base).map_err(err)?;
                        let seed = tempfile::Builder::new()
                            .prefix("sealed-")
                            .tempfile_in(seeds)
                            .map_err(err)?
                            .into_temp_path();
                        fs::rename(&stored.path, &seed).map_err(err)?;
                        node.files.track(&hash, &seed).map_err(err)?;
                        seed.keep().map_err(err)?;
                    }
                    if file.root.is_some() {
                        node.finish_reserved(&hash, -1);
                        node.finish_reserved(&hash, -2);
                    }
                    Ok::<_, String>(path)
                })
                .map_err(|e| if cancel.is_cancelled() { DOWNLOAD_CANCELLED.into() } else { e });
            if result.is_err() && attempt.is_cancelled() && !cancel.is_cancelled() {
                // Only committed ranges survive interruption.
                if let Some(b) = &last {
                    shoal.set(i, b.saved.saturating_mul(b.unit).min(file.size));
                }
                pending.insert(i);
                if let Some(batch) = &mut batch {
                    batch.interrupt();
                    shoal.unselected();
                }
                continue;
            }
            ids.remove(&i);
            shoal.set(i, 0);
            if result.is_err() {
                last = last.filter(|b| via != "BitTorrent" && b.saved < b.total);
            }
            self.record(
                &file.name,
                via,
                file.size,
                result.as_deref().map(Some),
                Some((file, hit, item.id, digest)),
                group.as_ref(),
                last.as_ref(),
            );
            match result {
                Ok(path) => {
                    finished += file.size;
                    saved(file, &path);
                    paths.push(path);
                }
                Err(e) if e == DOWNLOAD_CANCELLED => return Err(e),
                Err(e) => failures.push(format!("{}: {e}", file.name)),
            }
        }
        if failures.is_empty() {
            if hit.file.is_folder() && only.is_empty() {
                self.remember_saved(&hit.file.download_key(&hit.index_id), &dir.join(root));
            }
            return Ok(paths);
        }
        let more = failures.len().saturating_sub(10);
        failures.truncate(10);
        if more > 0 {
            failures.push(format!("{more} more files failed."));
        }
        Err(failures.join("\n"))
    }

    pub(crate) fn record_reader(&self, hit: &Hit) -> Result<Reader, String> {
        let mark = match &hit.version {
            None => index::meta(&crate::local_index(&self.dir, &hit.index_id)?)?.encryption_mark()?,
            Some(v) => {
                let version = parse_hash(v).ok_or("Invalid version hash")?;
                let bytes = self.files.get(&version).map_err(crate::protocol::err)?.ok_or("Unknown version")?;
                index::Manifest::decode(&bytes)?.marks()?.encryption
            }
        };
        Ok(crate::access::reader(&self.dir, mark.as_ref()))
    }

    pub(crate) fn native_file(&self, hash: &Hash, number: i64) -> Option<PathBuf> {
        edit::owned_partial(&self.history_db().ok()?, hash, number)
    }

    fn retrieve_ranges(
        &self,
        party: &Party,
        version: Option<crate::files::Hash>,
        root: &crate::files::Hash,
        size: u64,
        cancel: &DownloadCancel,
        mut progress: impl FnMut(u64, BlockMap) + Send,
    ) -> Result<Retrieved, String> {
        use crate::{files::RANGE_BYTES, protocol::err};
        use std::io::{Seek, Write};
        if size > crate::protocol::MAX_FILE_SIZE {
            return Err("File too large".into());
        }
        let stored = self.files.path(root);
        if self.files.has(root) {
            if fs::metadata(&stored).map_err(err)?.len() != size
                || blake3::Hasher::new()
                    .update_reader(crate::files::download_reader(&stored, cancel).map_err(err)?)
                    .map_err(err)?
                    .finalize()
                    .as_bytes()
                    != root
            {
                return Err(DAMAGED.into());
            }
            progress(size, BlockMap::native(size, size));
            return Ok(Retrieved { root: *root, path: stored, partial: false, _claim: None });
        }
        let tmp = party.native_partial(self, root, -1)?;
        let mut file =
            fs::File::options().read(true).write(true).create(true).truncate(false).open(&tmp).map_err(err)?;
        file.try_lock().map_err(|_| "Another download of this file is running")?;
        let saved = file.metadata().map_err(err)?.len();
        let start = if saved > size {
            0
        } else if saved == size {
            size
        } else {
            saved / RANGE_BYTES * RANGE_BYTES
        };
        file.set_len(start).map_err(err)?;
        file.seek(std::io::SeekFrom::Start(start)).map_err(err)?;
        let map = BlockMap::native(size, start);
        progress(start, map.clone());
        check_cancel(cancel)?;
        let observer = std::sync::Mutex::new((map, progress));
        let update = |offset, event| {
            let mut guard = observer.lock().unwrap();
            let (map, report) = &mut *guard;
            match event {
                Event::Started => map.begin(offset),
                Event::Received(ok) => map.received(offset, ok),
                Event::Saved => map.commit(offset),
            }
            report(map.bytes(), map.clone());
        };
        let fetcher = |peers| {
            let source = crate::net::Fetcher::new(self.files.clone(), peers);
            match version {
                Some(version) => source.routed(version),
                None => source,
            }
        };
        let lanes = Lanes { root, size, cancel, peers: &|| self.addresses(), fetcher: &fetcher, update: &update };
        // A bridged file must first be allowed to fall back to its other sources.
        let wait = party.wait_for_peers && party.rows[party.row].source.is_none();
        lanes.run(start, wait, |bytes| file.write_all(bytes).map_err(err))?;
        file.sync_all().map_err(err)?;
        drop(file);
        if self.native_file(root, -1).as_ref() != Some(&tmp) {
            return Err("The partial file was replaced. Nova left it untouched.".into());
        }
        if let Err(error) = self.files.verify(&tmp, Some(root), Some(cancel)) {
            if error.kind() == std::io::ErrorKind::InvalidData {
                self.finish_reserved(root, -1);
            }
            return Err(err(error));
        }
        Ok(Retrieved { root: *root, path: tmp, partial: true, _claim: None })
    }

    /// Verify a local file or destination partial. Other files may finish first.
    fn retrieve(
        &self,
        file: &FileEntry,
        version: Option<crate::files::Hash>,
        batch: &mut Option<torrent::pieces::Download>,
        party: &Party,
        cancel: &DownloadCancel,
        progress: &mut (dyn FnMut(&'static str, u64, Option<BlockMap>) + Send),
    ) -> Result<Option<Retrieved>, String> {
        let mut native_error = None;
        // The client may have most of it already.
        let begun = file.source.is_some() && batch.as_ref().is_some_and(|b| b.has_begun(file));
        let copy = self.torrent_copy(file);
        if let Some(hash) = file.root.as_ref().map(|r| parse_hash(r).ok_or("Invalid file root")).transpose()?.or(copy) {
            if !begun || self.files.has(&hash) {
                match self.retrieve_ranges(party, version, &hash, file.size, cancel, |n, map| {
                    let waiting = party.wait_for_peers && map.waiting();
                    progress(if waiting { WAITING } else { "Nova" }, n, Some(map))
                }) {
                    Ok(path) => return Ok(Some(path)),
                    // The torrent can replace a copy that was damaged.
                    Err(e) if copy.is_some() && e == DAMAGED => {
                        self.files.remove(&hash);
                    }
                    Err(e) if self.files.has(&hash) => return Err(e),
                    Err(e) => native_error = Some(e),
                }
            }
        }
        check_cancel(cancel)?;
        if file.index().is_some() {
            return Err("This entry is another index. Follow it instead.".into());
        }
        let Some(source) = &file.source else {
            return Err(native_error.unwrap_or_else(|| "No file source".into()));
        };
        let source = Source::from_json(source)?;
        if let Some(t) = source.torrent() {
            match self.retrieve_torrent(t, file, batch, party, cancel, progress) {
                Ok(None) => return Ok(None),
                Ok(Some(file)) => return Ok(Some(file)),
                Err(e) => native_error = Some(e),
            }
        }
        check_cancel(cancel)?;
        if let Source::Usenet(m) | Source::Mirrors(m) = &source {
            let root = file.root.as_deref().and_then(parse_hash).ok_or("Missing mirror root")?;
            if !m.links.is_empty() {
                match self.restore_links(file, m, party, cancel, |label, n| progress(label, n, None)) {
                    Ok(path) => return Ok(Some(Retrieved { root, path, partial: true, _claim: None })),
                    Err(e) => native_error = Some(e),
                }
                check_cancel(cancel)?;
            }
            if m.maps.is_empty() {
                return Err(native_error.unwrap_or_else(|| "No available mirror".into()));
            }
            if extensions::is_enabled(self.directory(), source.extension()) {
                progress("Usenet", 0, None);
                return self
                    .retrieve_usenet(file, m, version, party, cancel, |n| progress("Usenet", n, None))
                    .map(|path| Some(Retrieved { root, path, partial: true, _claim: None }));
            }
            return Err(format!(
                "{}. Enable the Usenet bridge to try the verified mirror.",
                native_error.unwrap_or_default()
            ));
        }
        Err(native_error.unwrap_or_else(|| "Unsupported source".into()))
    }

    /// Returns the hash that the file is stored by.
    fn retrieve_torrent(
        &self,
        t: &crate::entry::TorrentSource,
        file: &FileEntry,
        batch: &mut Option<torrent::pieces::Download>,
        party: &Party,
        cancel: &DownloadCancel,
        progress: &mut (dyn FnMut(&'static str, u64, Option<BlockMap>) + Send),
    ) -> Result<Option<Retrieved>, String> {
        let number = t.file()?;
        check_cancel(cancel)?;
        if !batch.as_ref().is_some_and(|b| b.has_begun(file)) {
            progress("Nova pieces", 0, None);
        }
        let download = torrent::pieces::Download::get(batch, self, t, cancel)?;
        if !download.has_begun(file) {
            if let Some((root, path)) = torrent::pieces::restore(self, download, t, file, party, cancel, progress)? {
                return Ok(Some(Retrieved { root, path, partial: true, _claim: None }));
            }
        }
        if !extensions::is_enabled(&self.dir, BITTORRENT) {
            return Err("Enable the BitTorrent bridge to contact the swarm.".into());
        }
        check_cancel(cancel)?;
        let runtime = self.runtime()?;
        let managed = match download.managed.take() {
            Some(managed) => {
                if !party.shoal.is_selected(&party.beside) {
                    managed.select(party.members(self, t)?)?;
                    party.shoal.selected(party.beside.clone());
                }
                managed
            }
            None => {
                progress("BitTorrent", 0, None);
                let files = party.members(self, t)?;
                let managed = runtime.block_on(self.bridge.join(&download.info, &download.full, files, || {
                    party.partials(self, t, &download.layout, Some(&download.info))
                }))?;
                party.shoal.selected(party.beside.clone());
                managed
            }
        };
        let managed = &*download.managed.insert(managed);
        let mut last_received = 0;
        let received = runtime.block_on(managed.receive(number, file.size, cancel, &mut |n, map, all| {
            if let Some(slot) = &download.permit {
                slot.received(n.saturating_sub(last_received));
                last_received = n;
            }
            party.shoal.update(&managed.selected(), all);
            progress("BitTorrent", n, map)
        }));
        let fetched = match received {
            Ok(Some(path)) => path,
            Ok(None) => {
                party.shoal.arrived(managed.ready());
                return Ok(None);
            }
            Err(e) => {
                if !cancel.is_cancelled() {
                    // The next file can try again.
                    download.managed = None;
                }
                return Err(e);
            }
        };
        // Placement briefly creates a second hard link before unlinking the partial.
        // A concurrent consumer must wait for the registered copy instead of treating
        // that link as a replacement or racing to remove the same source.
        let claim = runtime.block_on(managed.claim(number, cancel))?;
        let expected = file.root.as_deref().and_then(parse_hash);
        if managed.is_partial_path(number) && fetched.exists() && self.partial_file(t).as_ref() != Some(&fetched) {
            return Err("The torrent partial was replaced. Nova left it untouched.".into());
        }
        let root = match self.files.verify(&fetched, expected.as_ref(), Some(cancel)) {
            Ok((root, size)) if size == file.size => root,
            Ok(_) => return Err("Torrent size differs from the signed file".into()),
            // Another download of the same torrent was faster.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let copy = || {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    self.torrent_copy(file)
                };
                let root = self
                    .torrent_copy(file)
                    .or_else(|| std::iter::repeat_with(copy).take(50).flatten().next())
                    .ok_or_else(|| e.to_string())?;
                return Ok(Some(Retrieved { root, path: self.files.path(&root), partial: false, _claim: None }));
            }
            Err(e) => return Err(e.to_string()),
        };
        if !download.layout.private {
            download.layout.remember(&self.dir, [(root, download.layout.interval(number, file.size)?)]);
        }
        let _ = fs::remove_file(torrent::pieces::staged(self, t, number));
        Ok(Some(Retrieved { root, path: fetched, partial: true, _claim: Some(claim) }))
    }

    /// Note which stored file belongs to a torrent, so that it can be seeded and is not downloaded again.
    fn keep_torrent_file(&self, file: &FileEntry, root: &Hash, batch: &Option<torrent::pieces::Download>) {
        let source = file.source.as_ref().and_then(|s| Source::from_json(s).ok());
        let Some((t, number)) = source.as_ref().and_then(Source::torrent).and_then(|t| Some((t, t.file?))) else {
            return;
        };
        self.finish_partial(t, number);
        if let Some(managed) = batch.as_ref().and_then(|b| b.managed.as_ref()) {
            managed.took(number);
        }
        let on = extensions::is_enabled(&self.profile, BITTORRENT);
        if self.dir != self.profile || !on {
            return;
        }
        if let Err(e) = torrent::ledger::hold(&self.profile, t, number, root, file.size) {
            eprintln!("Seeding {}: {e}", file.name);
        }
    }
}

/// How far the files of a folder are that arrive at the same time.
#[derive(Default)]
struct Shoal(Mutex<Fish>);

#[derive(Default)]
struct Fish {
    /// By row, for files that are not finished.
    bytes: HashMap<usize, u64>,
    ready: Vec<usize>,
    /// What the client was last told to download.
    selected: Option<Option<Arc<HashSet<usize>>>>,
}

impl Shoal {
    fn set(&self, row: usize, bytes: u64) {
        let mut fish = self.0.lock().unwrap();
        if bytes == 0 {
            fish.bytes.remove(&row);
        } else {
            fish.bytes.insert(row, bytes);
        }
    }

    fn update(&self, files: &[torrent::Member], progress: &[u64]) {
        let mut fish = self.0.lock().unwrap();
        for m in files {
            if let Some(&n) = progress.get(m.file).filter(|n| **n > 0) {
                fish.bytes.insert(m.row, n.min(m.size));
            }
        }
    }

    fn arrived(&self, files: Vec<torrent::Member>) {
        // The first is taken from the end.
        self.0.lock().unwrap().ready = files.into_iter().rev().map(|m| m.row).collect();
    }

    fn next(&self, pending: &BTreeSet<usize>) -> Option<usize> {
        let mut fish = self.0.lock().unwrap();
        while let Some(row) = fish.ready.pop() {
            if pending.contains(&row) {
                return Some(row);
            }
        }
        None
    }

    fn selected(&self, files: Option<Arc<HashSet<usize>>>) {
        self.0.lock().unwrap().selected = Some(files);
    }

    /// Nothing is downloaded until files are selected again.
    fn unselected(&self) {
        self.0.lock().unwrap().selected = None;
    }

    fn is_selected(&self, files: &Option<Arc<HashSet<usize>>>) -> bool {
        match (&self.0.lock().unwrap().selected, files) {
            (Some(Some(a)), Some(b)) => Arc::ptr_eq(a, b),
            (Some(None), None) => true,
            _ => false,
        }
    }

    /// The bytes of all files but this one, and the files that are under way.
    fn beside(&self, row: usize, rows: &[FileEntry]) -> (u64, Vec<(String, u64, u64)>) {
        let fish = self.0.lock().unwrap();
        let others = fish.bytes.iter().filter(|(i, _)| **i != row);
        let sum = others.clone().map(|(_, n)| n).sum();
        let mut files: Vec<_> = others.map(|(i, n)| (*i, *n)).collect();
        files.sort_unstable();
        files.truncate(BESIDE);
        let entry = |(i, n): (usize, u64)| (rows[i].path.clone().unwrap_or_default(), n, rows[i].size);
        (sum, files.into_iter().map(entry).collect())
    }
}

/// Files under way that progress names. The sizes count all of them.
const BESIDE: usize = 500;

/// One file among those of its download.
pub(crate) struct Party<'a> {
    pub(crate) wait_for_peers: bool,
    pub(crate) destination: &'a Path,
    root: &'a Path,
    job: i64,
    shoal: &'a Shoal,
    row: usize,
    rows: &'a [FileEntry],
    kept: &'a [Option<PathBuf>],
    pending: &'a BTreeSet<usize>,
    beside: Option<Arc<HashSet<usize>>>,
}

impl Party<'_> {
    /// The files of a torrent that can be downloaded together with this one, which is the first.
    pub(crate) fn members(&self, node: &Nova, t: &crate::entry::TorrentSource) -> Result<Vec<torrent::Member>, String> {
        let held = torrent::ledger::held(&node.profile, &t.infohash, None);
        let has = |hash: &Hash, size: u64| node.files.size(hash).is_ok_and(|n| n == Some(size));
        let member = |&row: &usize| {
            let file = &self.rows[row];
            let source = file.source.as_ref()?;
            // All files of one entry have the same torrent.
            let number = source["file"].as_u64().or_else(|| source["mirrors"]["torrent"]["file"].as_u64())?;
            let stored = held.get(&number).is_some_and(|(root, size)| *size == file.size && has(root, *size))
                || file.root.as_deref().and_then(parse_hash).is_some_and(|root| has(&root, file.size));
            (!stored).then_some(torrent::Member { row, file: number as usize, size: file.size })
        };
        let first = torrent::Member { row: self.row, file: t.file()? as usize, size: self.rows[self.row].size };
        let chosen = |i: &&usize| self.beside.as_ref().is_none_or(|b| b.contains(i)) && self.kept[**i].is_none();
        let others = self.pending.iter().filter(chosen).filter_map(member).filter(|m| m.file != first.file);
        Ok([first].into_iter().chain(others).collect())
    }
}

/// Gets the small files of a folder together, before each is downloaded in its turn.
struct SmallFiles<'a> {
    node: &'a Nova,
    source: crate::net::Fetcher,
}

impl<'a> SmallFiles<'a> {
    fn new(node: &'a Nova, hit: &Hit) -> Self {
        let source = crate::net::Fetcher::new(node.files.clone(), vec![]);
        let version = hit.version.as_deref().and_then(parse_hash);
        Self { node, source: version.into_iter().fold(source, |source, version| source.routed(version)) }
    }

    /// Store a file if it is small and preserved here or at a peer. Any failure is left to the download itself.
    fn fetch(&mut self, party: &Party, cancel: &DownloadCancel) {
        let (i, rows, kept, pending) = (party.row, party.rows, party.kept, party.pending);
        let small = |i: usize| {
            let file = rows.get(i).filter(|f| f.size <= crate::net::SMALL && kept[i].is_none())?;
            Some((parse_hash(file.root.as_deref()?)?, file.size))
        };
        let Some((root, _)) = small(i).filter(|(root, _)| rows.len() > 1 && !self.node.files.has(root)) else { return };
        let save = |bytes: &[u8]| -> Result<(), String> {
            use crate::protocol::err;
            use std::io::Write;
            if crate::files::hash_bytes(bytes) != root {
                return Err(DAMAGED.into());
            }
            let path = party.native_partial(self.node, &root, -1)?;
            let mut file = fs::File::options().write(true).open(path).map_err(err)?;
            file.try_lock().map_err(err)?;
            file.write_all(bytes).map_err(err)?;
            file.set_len(bytes.len() as u64).map_err(err)
        };
        if let Ok(Some((_, bytes))) = self.node.files.whole(&root) {
            let _ = save(&bytes);
            return;
        }
        if !self.source.expects(&root) {
            self.source.set_sources(self.node.addresses());
            let next = pending.range(i..).chain(pending.range(..i)).filter_map(|i| small(*i));
            self.source.read_ahead(small(i).into_iter().chain(next).take(4096).collect::<Vec<_>>());
        }
        self.source.cancel_with(cancel);
        if let Some(bytes) = self.source.ahead(&root) {
            let _ = save(&bytes);
        }
    }
}

fn place_download(
    base: &Path,
    folder: &Path,
    file: &FileEntry,
    reader: &Reader,
    retrieved: &Retrieved,
    cancel: &DownloadCancel,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    fs::create_dir_all(base).map_err(|e| e.to_string())?;
    let mut dir = base.to_owned();
    for part in folder {
        dir.push(part);
        match fs::create_dir(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && !dir.is_symlink() && dir.is_dir() => (),
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    let stored = &retrieved.path;
    let name = safe_file_name(&file.name);
    if retrieved.partial && file.plain.is_none() && matches!(reader, Reader::Plain) {
        let dest = unique_path(&dir, &name);
        check_cancel(cancel)?;
        crate::moving::Moving::unseen(|moving| edit::stage(stored, &dest, moving))?;
        if let Err(error) = fs::remove_file(stored) {
            let _ = fs::remove_file(&dest);
            return Err(error.to_string());
        }
        return Ok(dest);
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
    // Decrypt only the destination copy.
    match (&file.plain, reader) {
        (None, Reader::Plain) => {
            crate::files::copy_download(stored, tmp.as_file_mut(), cancel).map_err(crate::protocol::err)?;
        }
        (Some(plain), Reader::Key(cipher)) => {
            let source = crate::files::download_reader(stored, cancel).map_err(crate::protocol::err)?;
            cipher.open_file(&parse_hash(plain).ok_or("Bad file hash")?, source, &mut tmp)?;
        }
        (Some(_), Reader::Sealed) => return Err(crate::access::NO_KEY.into()),
        _ => return Err("File record does not match the index's encryption setting".into()),
    }
    loop {
        let dest = unique_path(&dir, &name);
        check_cancel(cancel)?;
        match tmp.persist_noclobber(&dest) {
            Ok(_) => return Ok(dest),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => tmp = e.file,
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn member_folder(file: &FileEntry) -> PathBuf {
    file.path.as_ref().and_then(|p| p.rsplit_once('/')).map(|(prefix, _)| safe_folder(prefix)).unwrap_or_default()
}

/// Finished files, and as many folders, that the history keeps. It once kept 300.
const KEPT: usize = 100_000;

fn keep_more(db: &Connection) -> rusqlite::Result<()> {
    let old =
        "SELECT count(*) FROM sqlite_master WHERE name IN ('history_limit','folder_limit') AND sql LIKE '% 300;%'";
    if db.query_row(old, [], |r| r.get::<_, i64>(0))? == 0 {
        return Ok(());
    }
    db.execute_batch(&format!(
        "BEGIN IMMEDIATE;
        DROP TRIGGER IF EXISTS history_limit;
        DROP TRIGGER IF EXISTS folder_limit;
        CREATE TRIGGER history_limit AFTER INSERT ON history BEGIN
            DELETE FROM history WHERE folder IS NULL AND rowid <= NEW.rowid - {KEPT};
        END;
        CREATE TRIGGER folder_limit AFTER INSERT ON folders BEGIN
            DELETE FROM folders WHERE last <= NEW.last - {KEPT};
        END;
        COMMIT;"
    ))
}

/// The columns that [`transfer`] reads.
const TRANSFERS: &str = "SELECT h.name,via,h.size,finished,h.path,error,h.rowid,b.id,b.unit,b.total,b.saved,
    f.id,f.name,f.path,f.size,f.kept,h.file,coalesce(h.entry,f.entry),h.key
    FROM history h LEFT JOIN download_blocks b ON h.rowid=b.transfer LEFT JOIN folders f ON h.folder=f.id";

fn read_entry(json: Option<String>) -> Option<Hit> {
    serde_json::from_str(&json?).ok()
}

fn transfer(r: &rusqlite::Row<'_>) -> rusqlite::Result<Transfer> {
    let size = r.get::<_, i64>(2)?.max(0) as u64;
    let via: String = r.get(1)?;
    let error: Option<String> = r.get(5)?;
    let blocks = if let Some(id) = r.get::<_, Option<i64>>(7)? {
        let mut b = BlockMap::native(size, 0);
        b.id = id;
        b.torrent = matches!(via.as_str(), "BitTorrent" | "Nova pieces" | "Nova + BitTorrent");
        b.unit = r.get::<_, i64>(8)?.max(0) as u64;
        b.total = r.get::<_, i64>(9)? as u64;
        b.saved = r.get::<_, i64>(10)? as u64;
        (b.total <= size && b.unit > 0 && b.saved <= b.total).then_some(b)
    } else if via != "Index" && error.is_none() {
        let mut b = BlockMap::native(size, size);
        b.id = -r.get::<_, i64>(6)?;
        Some(b)
    } else {
        None
    };
    let folder = match r.get::<_, Option<i64>>(11)? {
        None => None,
        Some(id) => Some(FolderTransfer {
            id,
            name: r.get(12)?,
            path: r.get::<_, String>(13)?.into(),
            size: r.get::<_, i64>(14)?.max(0) as u64,
            kept: r.get::<_, i64>(15)?.max(0) as u64,
            file: r.get(16)?,
        }),
    };
    Ok(Transfer {
        name: r.get(0)?,
        index_id: if via == "Index" {
            r.get::<_, Option<String>>(18)?.filter(|id| parse_hash(id).is_some())
        } else {
            None
        },
        folder,
        via,
        size,
        blocks,
        finished: r.get::<_, i64>(3)? as u64,
        path: r.get::<_, Option<String>>(4)?.map(Into::into),
        error,
        entry: read_entry(r.get(17)?),
    })
}

/// Bring a history from before folders up to date. The keys of saved files name their place in a folder.
fn group_history(db: &mut Connection) -> rusqlite::Result<()> {
    let known = "SELECT count(*) FROM pragma_table_info('history') WHERE name='folder'";
    if db.query_row(known, [], |r| r.get::<_, i64>(0))? != 0 {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.query_row(known, [], |r| r.get::<_, i64>(0))? != 0 {
        return Ok(());
    }
    tx.execute_batch(
        "ALTER TABLE history ADD COLUMN folder INTEGER;
        ALTER TABLE history ADD COLUMN file TEXT;
        DROP TRIGGER IF EXISTS history_limit;
        CREATE INDEX history_folder ON history (folder);
        CREATE TRIGGER history_limit AFTER INSERT ON history BEGIN
            DELETE FROM history WHERE folder IS NULL AND rowid <= NEW.rowid - 300;
        END;
        CREATE TRIGGER folder_limit AFTER INSERT ON folders BEGIN
            DELETE FROM folders WHERE last <= NEW.last - 300;
        END;
        CREATE TRIGGER forget_folder AFTER DELETE ON folders BEGIN
            DELETE FROM history WHERE folder = OLD.id;
        END;",
    )?;
    let rows = {
        let mut find = tx.prepare(
            "SELECT h.rowid,h.size,h.path,s.key FROM history h JOIN saved_files s ON s.path=h.path ORDER BY h.rowid",
        )?;
        let rows = find.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut folders = std::collections::HashMap::<PathBuf, i64>::new();
    for (row, size, path, key) in rows {
        // Torrent keys hold an info hash and a file number instead of a root.
        let parts = if key.contains(":\"") { 5 } else { 4 };
        let Some(file) = key.splitn(parts, ':').nth(parts - 1) else { continue };
        let depth = 1 + file.rsplit_once('/').map_or(0, |(prefix, _)| safe_folder(prefix).components().count());
        let Some(folder) = Path::new(&path).ancestors().nth(depth) else { continue };
        let Some(name) = folder.file_name() else { continue };
        let id = *folders.entry(folder.to_owned()).or_insert_with(|| rand::random::<i64>() & i64::MAX);
        tx.execute(
            "INSERT INTO folders VALUES (?,?,?,?,0,?)
            ON CONFLICT (id) DO UPDATE SET last=excluded.last, size=size+excluded.size",
            params![id, name.to_string_lossy(), folder.to_string_lossy(), size, row],
        )?;
        tx.execute("UPDATE history SET folder=?, file=? WHERE rowid=?", params![id, file, row])?;
    }
    tx.commit()
}

/// Bring a history that does not say which entries it holds up to date, as far as the keys of saved files tell.
fn name_entries(db: &mut Connection) -> rusqlite::Result<()> {
    let known = "SELECT count(*) FROM pragma_table_info('history') WHERE name='key'";
    if db.query_row(known, [], |r| r.get::<_, i64>(0))? != 0 {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.query_row(known, [], |r| r.get::<_, i64>(0))? != 0 {
        return Ok(());
    }
    tx.execute_batch(
        "ALTER TABLE history ADD COLUMN key TEXT;
        ALTER TABLE history ADD COLUMN entry TEXT;
        ALTER TABLE folders ADD COLUMN key TEXT;
        ALTER TABLE folders ADD COLUMN entry TEXT;
        CREATE INDEX history_key ON history (key);
        CREATE INDEX folder_key ON folders (key);",
    )?;
    let rows = {
        let mut find = tx.prepare("SELECT h.rowid,s.key FROM history h JOIN saved_files s ON s.path=h.path")?;
        let rows = find.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (row, key) in rows {
        tx.execute("UPDATE history SET key=? WHERE rowid=?", params![key, row])?;
    }
    tx.commit()
}

fn safe_folder(path: &str) -> PathBuf {
    path.split(['/', '\\'])
        .filter(|c| !c.trim().is_empty() && !c.trim().trim_matches('.').is_empty())
        .map(safe_file_name)
        .collect()
}

fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    // Strip direction controls that can disguise extensions.
    let cleaned: String = base
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || crate::is_deceptive(c) { '_' } else { c })
        .collect();
    let trimmed = shorten(cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace()));
    if trimmed.is_empty() {
        "download".to_string()
    } else if is_device(&trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed
    }
}

/// Windows device names stay reserved with any extension.
pub(crate) fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let digit = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
    digit.is_some_and(|d| matches!(d.chars().next(), Some('0'..='9' | '¹' | '²' | '³')) && d.chars().count() == 1)
}

fn shorten(name: &str) -> String {
    const MAX: usize = 200;
    if name.len() <= MAX {
        return name.to_owned();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if ext.len() <= 32 => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let mut end = (MAX - ext.len()).min(stem.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", stem[..end].trim_end())
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if candidate.symlink_metadata().is_err() {
        return candidate;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| p.symlink_metadata().is_err())
        .expect("some suffix is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_first_reads_share_one_history_schema() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    assert!(node.history_order().unwrap().is_empty());
                });
            }
        });
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nova-lib-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn folder_downloads_are_one_group_that_counts_kept_files() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path().join("profile")).unwrap();
        let index = node.create_index("Music").unwrap();
        let album = dir.path().join("Album");
        fs::create_dir_all(album.join("Disc 1")).unwrap();
        for (name, size) in [("Disc 1/a.bin", 1000), ("Disc 1/b.bin", 2000), ("cover.png", 500)] {
            fs::write(album.join(name), vec![7; size]).unwrap();
        }
        node.add_files(&index.id, &[album], &Default::default()).unwrap();
        let hit = node.file(&index.id, 1).unwrap();
        let out = dir.path().join("out");
        node.download(&hit, &["Disc 1/a.bin".into()], Some(&out), |_| {}).unwrap();
        let first = node.history().unwrap().remove(0).folder.unwrap();
        assert_eq!((first.name.as_str(), first.size, first.kept), ("Album", 1000, 0));
        assert_eq!((first.file.as_str(), first.path), ("Disc 1/a.bin", out.join("Album")));

        let mut seen = vec![];
        node.download(&hit, &[], Some(&out), |p| seen.push(p.folder.unwrap())).unwrap();
        assert!(seen.windows(2).all(|w| w[0].id == w[1].id && w[0].done <= w[1].done));
        assert_eq!((seen[0].total, seen.last().unwrap().done), (3500, 3500));
        let history = node.history().unwrap();
        assert_eq!(history.len(), 3);
        for t in &history[..2] {
            let f = t.folder.as_ref().unwrap();
            assert_eq!((f.id, f.size, f.kept), (seen[0].id, 3500, 1000));
        }
        node.record("single.bin", "Nova", 5, Ok(None), None, None, None);
        assert_eq!(node.history().unwrap()[0].folder, None);
        let last = |hit: &Hit| node.last_transfers(std::slice::from_ref(hit)).unwrap().remove(0);
        let past = last(&hit).unwrap().err().unwrap();
        assert_eq!((past.folder.id, past.done), (seen[0].id, 3500));
        let same = |found: Option<Hit>| found.unwrap().file.download_key("") == hit.file.download_key("");
        assert!(same(past.entry) && history.iter().all(|t| same(t.entry.clone())));

        // Entries from before they were kept are found by the keys of saved files.
        let db = node.history_db().unwrap();
        db.execute_batch(
            "DROP INDEX history_key; DROP INDEX folder_key;
            ALTER TABLE history DROP COLUMN key; ALTER TABLE history DROP COLUMN entry;
            ALTER TABLE folders DROP COLUMN key; ALTER TABLE folders DROP COLUMN entry;",
        )
        .unwrap();
        assert!(last(&hit).is_none());
        node.complete_history().unwrap();
        assert!(same(last(&hit).unwrap().err().unwrap().entry));
        node.clear_history(&[]).unwrap();
        assert!(node.history().unwrap().is_empty() && last(&hit).is_none());
    }

    #[test]
    fn a_long_folder_stays_whole_and_leaves_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let folder = |id| FolderTransfer {
            id,
            name: "Big".into(),
            path: dir.path().into(),
            size: 320,
            kept: 0,
            file: "x".into(),
        };
        for _ in 0..320 {
            node.record("x", "Nova", 1, Ok(None), None, Some(&folder(1)), None);
        }
        assert_eq!(node.history().unwrap().len(), 320);
        node.record("y", "Nova", 1, Ok(None), None, Some(&folder(2)), None);
        assert_eq!(node.history().unwrap().len(), 321);
        node.history_db().unwrap().execute("UPDATE folders SET last=-200000 WHERE id=1", []).unwrap();
        node.record("z", "Nova", 1, Ok(None), None, Some(&folder(3)), None);
        assert_eq!(node.history().unwrap().len(), 2);
        node.record("alone", "Nova", 1, Ok(None), None, None, None);
        let fail = "No peer".to_owned();
        node.record("w", "Nova pieces", 7, Err(&fail), None, Some(&folder(3)), None);
        let order = node.history_order().unwrap();
        assert!(matches!(order[..], [Past::Folder(3), Past::File(_), Past::Folder(2)]));
        let members = node.history_members(3).unwrap();
        let mut entries = node.history_entries(&[order[0], order[1], Past::File(members[1]), Past::Folder(9)]).unwrap();
        assert!(entries.pop().unwrap().is_none());
        assert_eq!(entries.pop().unwrap().unwrap().unwrap().error, Some(fail));
        assert_eq!(entries.pop().unwrap().unwrap().unwrap().name, "alone");
        let past = entries.pop().unwrap().unwrap().err().unwrap();
        assert_eq!(
            (past.done, past.failed, past.cancelled, past.via.join(" ")),
            (1, 1, false, "Nova Nova pieces".into())
        );
        node.clear_history(&[3]).unwrap();
        let left = node.history().unwrap();
        assert_eq!((left.len(), left[0].folder.as_ref().unwrap().id), (2, 3));
    }

    #[test]
    fn an_older_history_is_grouped_by_folder() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let db = Connection::open(dir.path().join("transfers.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE history (name TEXT, via TEXT, size INTEGER, finished INTEGER, path TEXT, error TEXT);
            CREATE TABLE saved_files (key TEXT PRIMARY KEY, path TEXT NOT NULL) WITHOUT ROWID;
            CREATE TRIGGER history_limit AFTER INSERT ON history BEGIN
                DELETE FROM history WHERE rowid <= NEW.rowid - 300;
            END;",
        )
        .unwrap();
        let base = dir.path().join("out");
        let torrent = format!("i:2:{}:{}", serde_json::json!("beef"), 4);
        for (key, path, size) in [
            ("i:1:root:Disc 1/a.bin".to_owned(), "Album/Disc 1/a.bin", 10),
            ("i:1:root:cover.png".into(), "Album/cover.png", 5),
            ("i:3:root".into(), "single.bin", 7),
            (torrent.clone(), "torrent.bin", 8),
            (torrent + ":sub/b.bin", "Pack/sub/b.bin", 9),
        ] {
            let path = base.join(path).to_string_lossy().into_owned();
            db.execute("INSERT INTO saved_files VALUES (?,?)", [&key, &path]).unwrap();
            db.execute("INSERT INTO history VALUES ('n','Nova',?,0,?,NULL)", params![size, path]).unwrap();
        }
        let folders: Vec<_> = node.history().unwrap().into_iter().map(|t| t.folder).collect();
        let shown = |f: &Option<FolderTransfer>| f.as_ref().map(|f| (f.name.clone(), f.file.clone(), f.size));
        assert_eq!(
            folders.iter().map(shown).collect::<Vec<_>>(),
            [
                Some(("Pack".into(), "sub/b.bin".into(), 9)),
                None,
                None,
                Some(("Album".into(), "cover.png".into(), 15)),
                Some(("Album".into(), "Disc 1/a.bin".into(), 15)),
            ]
        );
        assert_eq!(folders[3].as_ref().unwrap().path, base.join("Album"));
        assert_eq!(node.history().unwrap().len(), 5);
    }

    #[test]
    fn block_history_handles_older_files_pruning_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let db = node.history_db().unwrap();
        node.record("old.bin", "Nova", 2 * crate::files::RANGE_BYTES + 1, Ok(None), None, None, None);
        assert_eq!(node.history().unwrap()[0].blocks.as_ref().unwrap().counts().downloaded, 3);
        let map = BlockMap::native(100, 100);
        node.record("new.bin", "Nova", 100, Ok(None), None, None, Some(&map));
        let count = || db.query_row("SELECT COUNT(*) FROM download_blocks", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count(), 1);
        db.execute(
            "INSERT INTO history(rowid,name,via,size,finished) VALUES (?,'files','Index',10,0)",
            [KEPT as i64 + 2],
        )
        .unwrap();
        assert_eq!(count(), 0);
        assert!(node.history().unwrap()[0].blocks.is_none());
        node.record("new.bin", "Nova", 100, Ok(None), None, None, Some(&map));
        assert_eq!(count(), 1);
        node.clear_history(&[]).unwrap();
        assert_eq!(count(), 0);
    }

    #[test]
    fn file_names_are_sanitized() {
        assert_eq!(safe_file_name("photo.bin"), "photo.bin");
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("C:\\Users\\x\\evil.exe"), "evil.exe");
        assert_eq!(safe_file_name("a<b>c:d.txt"), "a_b_c_d.txt");
        assert_eq!(safe_file_name("..."), "download");
        assert_eq!(safe_file_name(""), "download");
        assert_eq!(safe_file_name("invoice\u{202e}fdp.exe"), "invoice_fdp.exe");
        for device in ["NUL", "con.txt", "Com1.tar.gz", "LPT9", "COM¹", "aux .c"] {
            assert_eq!(safe_file_name(device), format!("_{device}"));
        }
        for fine in ["console.txt", "COM10", "COMX", "nullable.rs"] {
            assert_eq!(safe_file_name(fine), fine);
        }
        let long = safe_file_name(&format!("{}.tar", "é".repeat(400)));
        assert!(long.len() <= 200 && long.ends_with("é.tar"), "{long}");
        assert!(safe_file_name(&"x".repeat(4096)).len() <= 200);
    }

    #[test]
    fn folders_stay_inside_downloads() {
        assert_eq!(safe_folder(""), PathBuf::new());
        assert_eq!(safe_folder("ubuntu/extras"), PathBuf::from("ubuntu").join("extras"));
        assert_eq!(safe_folder("../../etc"), PathBuf::from("etc"));
        assert_eq!(safe_folder("/abs/./x/"), PathBuf::from("abs").join("x"));
        assert_eq!(safe_folder("a<b>\\c:d"), PathBuf::from("a_b_").join("c_d"));
        assert_eq!(safe_folder("..."), PathBuf::new());
    }

    #[test]
    fn download_paths_do_not_collide() {
        let dir = temp_dir("dl");
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a.txt"));
        fs::write(dir.join("a.txt"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (1).txt"));
        fs::write(dir.join("a (1).txt"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (2).txt"));
        fs::write(dir.join("noext"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "noext"), dir.join("noext (1)"));
    }
}
