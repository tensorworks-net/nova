use crate::{
    access::Reader,
    entry::Source,
    extensions, index,
    lanes::{Event, Lanes},
    parse_hash, torrent, BlockMap, DownloadLocation, FetchOutcome, FileEntry, Hit, Nova, BITTORRENT, SEED,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
pub use tokio_util::sync::CancellationToken as DownloadCancel;

pub const DOWNLOAD_CANCELLED: &str = "Download cancelled";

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
#[derive(Clone, Copy, Debug, PartialEq)]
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

#[derive(Clone, Debug, PartialEq)]
pub struct FolderProgress {
    pub id: i64,
    pub name: String,
    pub file: String,
    pub done: u64,
    pub total: u64,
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
            Some(locations) => {
                crate::replication::configure(&self.profile, locations, forget_offline, |stores| commit(Some(stores)))
            }
            None => commit(None),
        }
    }

    fn history_db(&self) -> Result<Connection, String> {
        let mut db = Connection::open(self.profile.join("transfers.sqlite")).map_err(|e| e.to_string())?;
        // A foreground read can race the desktop's page preloader on first open.
        // Take the write lock before reading the schema for any DDL.
        let initialized = db
            .query_row(
                "SELECT count(*) = 5 FROM sqlite_master WHERE name IN
                 ('history','download_blocks','saved_files','forget_blocks','folders')",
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
                CREATE TABLE IF NOT EXISTS folders (
                    id INTEGER PRIMARY KEY, name TEXT, path TEXT, size INTEGER, kept INTEGER, last INTEGER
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
        from: Option<(&FileEntry, &Hit)>,
        folder: Option<&FolderTransfer>,
        blocks: Option<&BlockMap>,
    ) {
        let (saved_file, error) = (saved.ok().flatten(), saved.err());
        let key = from.map(|(file, hit)| file.download_key(&hit.index_id));
        let entry = from.and_then(|(_, hit)| serde_json::to_string(hit).ok());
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
                        from.map(|(_, hit)| hit.file.download_key(&hit.index_id)),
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
                "SELECT f.name,f.path,f.size,f.kept,h.finished,f.entry FROM folders f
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
                        Ok((folder, r.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64, read_entry(r.get(5)?)))
                    })
                    .optional()?;
                let Some((folder, finished, entry)) = folder else {
                    out.push(None);
                    continue;
                };
                let (done, failed, cancelled) = totals.query_row(params![id, DOWNLOAD_CANCELLED], |r| {
                    Ok((r.get::<_, f64>(0)? as u64, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? > 0))
                })?;
                let via = vias.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>()?;
                let done = folder.kept.saturating_add(done);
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

    /// Forget finished transfers, except the files of these folders, which are still downloading.
    pub fn clear_history(&self, running: &[i64]) -> Result<(), String> {
        let ids = running.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        self.history_db()?
            .execute_batch(&format!(
                "DELETE FROM history WHERE folder IS NULL OR folder NOT IN ({ids});
                DELETE FROM folders WHERE id NOT IN ({ids});"
            ))
            .map_err(|e| e.to_string())
    }

    pub fn fetch_light(&self, version: &str, approved: Option<&str>) -> Result<FetchOutcome, String> {
        self.with_invite(version, |node, version, key| {
            node.fetch_version(version, key, approved, true, false, |_, _| {})
        })
    }

    pub fn fetch(
        &self,
        version: &str,
        approved: Option<&str>,
        report: impl FnMut(u64, u64),
    ) -> Result<FetchOutcome, String> {
        let result = self.with_invite(version, |node, version, key| {
            node.fetch_version(version, key, approved, false, false, report)
        });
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
            |_, pending| Ok((*pending.first().unwrap(), cancel.clone())),
            progress,
            saved,
        )
    }

    /// Choose the next pending file and an interrupt token before each attempt.
    /// Return a child of `cancel` to interrupt one attempt and yield the file
    /// back to the scheduler. Cancelling the parent ends the entire download.
    #[allow(clippy::too_many_arguments)]
    pub fn download_scheduled(
        &self,
        hit: &Hit,
        only: &[String],
        destination: Option<&Path>,
        cancel: &DownloadCancel,
        mut choose: impl FnMut(&[FileEntry], &BTreeSet<usize>) -> Result<(usize, DownloadCancel), String>,
        mut progress: impl FnMut(Progress) + Send,
        mut saved: impl FnMut(&FileEntry, &Path),
    ) -> Result<Vec<PathBuf>, String> {
        check_cancel(cancel)?;
        let node = self.of(&hit.index_id);
        let dir = match destination {
            Some(path) => path.to_path_buf(),
            None => self.downloads_dir()?,
        };
        let mut root = PathBuf::new();
        let mut kept = vec![];
        let rows = if hit.file.is_folder() {
            let mut files = self.folder_files(hit)?;
            if !only.is_empty() {
                crate::folder::choose(&mut files, only, &hit.file.name)?;
            }
            root.push(safe_file_name(&hit.file.name));
            let rows: Vec<_> = files.iter().map(|f| hit.file.member(f)).collect();
            let hits: Vec<_> = rows.iter().map(|file| Hit { file: file.clone(), ..hit.clone() }).collect();
            kept = self.download_paths(&hits)?;
            rows
        } else if only.is_empty() {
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
            id: rand::random::<i64>() & i64::MAX,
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
        let mut partial = std::collections::HashMap::new();
        let mut small = SmallFiles::new(&node, hit);
        while !pending.is_empty() {
            check_cancel(cancel)?;
            let (i, attempt) = choose(&rows, &pending)?;
            check_cancel(cancel)?;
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
            let (id, previous) = partial.remove(&i).unwrap_or_else(|| (rand::random::<i64>() & i64::MAX, 0));
            finished = finished.saturating_sub(previous);
            let mut last: Option<BlockMap> = None;
            let mut report = |source: &'static str, done, mut blocks: Option<BlockMap>| {
                via = source;
                if let Some(b) = &mut blocks {
                    b.id = id;
                    if !b.torrent && last.as_ref().is_some_and(|prev| prev.saved != b.saved) {
                        last = blocks;
                        return;
                    }
                }
                last = blocks.clone();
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
                        done: finished + done.min(file.size),
                        total: g.size,
                    }),
                    blocks,
                });
            };
            small.fetch(i, &rows, &kept, &pending, &attempt);
            let stored =
                node.retrieve(file, hit.version.as_deref().and_then(parse_hash), &mut batch, &attempt, &mut report);
            let result = stored
                .and_then(|stored| place_download(&dir, &folder, file, &reader, &stored, &attempt))
                .map_err(|e| if cancel.is_cancelled() { DOWNLOAD_CANCELLED.into() } else { e });
            if result.is_err() && attempt.is_cancelled() && !cancel.is_cancelled() {
                // Only committed ranges survive interruption. A cached torrent
                // client also holds the interrupted token and must be reopened.
                let bytes = last.as_ref().map_or(previous, |b| b.saved.saturating_mul(b.unit).min(file.size));
                partial.insert(i, (id, bytes));
                finished = finished.saturating_add(bytes);
                pending.insert(i);
                batch = None;
                continue;
            }
            if result.is_err() {
                last = last.filter(|b| via != "BitTorrent" && b.saved < b.total);
            }
            self.record(
                &file.name,
                via,
                file.size,
                result.as_deref().map(Some),
                Some((file, hit)),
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

    fn retrieve_ranges(
        &self,
        version: Option<crate::files::Hash>,
        root: &crate::files::Hash,
        size: u64,
        cancel: &DownloadCancel,
        mut progress: impl FnMut(u64, BlockMap) + Send,
    ) -> Result<PathBuf, String> {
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
                return Err("The stored file failed verification.".into());
            }
            progress(size, BlockMap::native(size, size));
            return Ok(stored);
        }
        let tmp = stored.with_extension("download");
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
        lanes.run(start, |bytes| file.write_all(bytes).map_err(err))?;
        file.sync_all().map_err(err)?;
        drop(file);
        self.files.finish_download(&tmp, root, cancel)
    }

    fn retrieve(
        &self,
        file: &FileEntry,
        version: Option<crate::files::Hash>,
        batch: &mut Option<torrent::pieces::Download>,
        cancel: &DownloadCancel,
        progress: &mut (dyn FnMut(&'static str, u64, Option<BlockMap>) + Send),
    ) -> Result<PathBuf, String> {
        let mut native_error = None;
        if let Some(root) = &file.root {
            let hash = parse_hash(root).ok_or("Invalid file root")?;
            match self.retrieve_ranges(version, &hash, file.size, cancel, |n, map| progress("Nova", n, Some(map))) {
                Ok(path) => return Ok(path),
                Err(e) if self.files.has(&hash) => return Err(e),
                Err(e) => native_error = Some(e),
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
            match self.retrieve_torrent(t, file, batch, cancel, progress) {
                Ok(path) => return Ok(path),
                Err(e) => native_error = Some(e),
            }
        }
        check_cancel(cancel)?;
        if let Source::Usenet(m) | Source::Mirrors(m) = &source {
            if !m.links.is_empty() {
                match self.restore_links(file, m, cancel, |label, n| progress(label, n, None)) {
                    Ok(path) => return Ok(path),
                    Err(e) => native_error = Some(e),
                }
                check_cancel(cancel)?;
            }
            if m.maps.is_empty() {
                return Err(native_error.unwrap_or_else(|| "No available mirror".into()));
            }
            if extensions::is_enabled(self.directory(), source.extension()) {
                progress("Usenet", 0, None);
                return self.retrieve_usenet(file, m, version, cancel, |n| progress("Usenet", n, None));
            }
            return Err(format!(
                "{}. Enable the Usenet bridge to try the verified mirror.",
                native_error.unwrap_or_default()
            ));
        }
        Err(native_error.unwrap_or_else(|| "Unsupported source".into()))
    }

    fn retrieve_torrent(
        &self,
        t: &crate::entry::TorrentSource,
        file: &FileEntry,
        batch: &mut Option<torrent::pieces::Download>,
        cancel: &DownloadCancel,
        progress: &mut (dyn FnMut(&'static str, u64, Option<BlockMap>) + Send),
    ) -> Result<PathBuf, String> {
        progress("Nova pieces", 0, None);
        check_cancel(cancel)?;
        let download = torrent::pieces::Download::get(batch, self, t, cancel)?;
        if let Some(path) = torrent::pieces::restore(self, download, t, file, cancel, progress)? {
            return Ok(path);
        }
        if !extensions::is_enabled(&self.dir, BITTORRENT) {
            return Err("Enable the BitTorrent bridge to contact the swarm.".into());
        }
        progress("BitTorrent", 0, None);
        check_cancel(cancel)?;
        let seed = extensions::option(&self.profile, BITTORRENT, SEED);
        if self.runtime.get().is_none() {
            let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
            let _ = self.runtime.set(rt);
        }
        let fetched = self.runtime.get().unwrap().block_on(self.bridge.download(
            &download.info,
            t,
            file.size,
            seed,
            cancel,
            &mut |n, map| progress("BitTorrent", n, map),
        ))?;
        let (root, size) = self
            .files
            .import_download(&fetched, file.root.as_deref().and_then(parse_hash).as_ref(), file.size, cancel)
            .map_err(|e| e.to_string())?;
        if !seed {
            let _ = fs::remove_file(&fetched);
        }
        if size != file.size || file.root.as_ref().is_some_and(|r| parse_hash(r) != Some(root)) {
            return Err("Torrent contents do not match the signed file.".into());
        }
        download.layout.remember(&self.dir, [(root, download.layout.interval(t.file()?, file.size)?)]);
        Ok(self.files.path(&root))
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

    /// Store a file if it is small and peers have it. Any failure is left to the download itself.
    fn fetch(
        &mut self,
        i: usize,
        rows: &[FileEntry],
        kept: &[Option<PathBuf>],
        pending: &BTreeSet<usize>,
        cancel: &DownloadCancel,
    ) {
        let small = |i: usize| {
            let file = rows.get(i).filter(|f| f.size <= crate::net::SMALL && kept[i].is_none())?;
            Some((parse_hash(file.root.as_deref()?)?, file.size))
        };
        let Some((root, _)) = small(i).filter(|(root, _)| rows.len() > 1 && !self.node.files.has(root)) else { return };
        if !self.source.expects(&root) {
            self.source.set_sources(self.node.addresses());
            let next = pending.range(i..).chain(pending.range(..i)).filter_map(|i| small(*i));
            self.source.read_ahead(small(i).into_iter().chain(next).take(4096).collect::<Vec<_>>());
        }
        self.source.cancel_with(cancel);
        if let Some(bytes) = self.source.ahead(&root) {
            let _ = self.node.files.import_bytes(&bytes);
        }
    }
}

fn place_download(
    base: &Path,
    folder: &Path,
    file: &FileEntry,
    reader: &Reader,
    stored: &Path,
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
    let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
    let mut source = crate::files::download_reader(stored, cancel).map_err(crate::protocol::err)?;
    // Decrypt only the destination copy.
    match (&file.plain, reader) {
        (None, Reader::Plain) => {
            std::io::copy(&mut source, &mut tmp).map_err(|e| e.to_string())?;
        }
        (Some(plain), Reader::Key(cipher)) => {
            cipher.open_file(&parse_hash(plain).ok_or("Bad file hash")?, source, &mut tmp)?;
        }
        (Some(_), Reader::Sealed) => return Err(crate::access::NO_KEY.into()),
        _ => return Err("File record does not match the index's encryption setting".into()),
    }
    let name = safe_file_name(&file.name);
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
