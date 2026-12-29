//! Change a single transfer without treating a shared download directory as its property.
use super::{read_entry, Past, DOWNLOAD_CANCELLED};
use crate::{moving::Moving, parse_hash, protocol::err, DownloadCancel, FileEntry, Nova};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub enum TransferChange {
    SetLocation(PathBuf),
    Delete { files: bool },
}

#[derive(Debug)]
pub enum TransferTarget {
    /// The worker must have stopped before changing its destination.
    Queued(i64),
    /// Check the visible identity too, because SQLite can reuse a history row ID.
    History { row: Past, name: String, path: Option<PathBuf> },
}

#[derive(PartialEq)]
struct Output {
    id: i64,
    path: PathBuf,
    size: u64,
    digest: Option<String>,
    member: Option<String>,
}

#[derive(Default, PartialEq)]
struct Manifest {
    row: Option<Past>,
    path: Option<PathBuf>,
    entry: Option<String>,
    outputs: Vec<Output>,
}

const CHANGED: &str = "The transfer has changed. Select the transfer again and retry.";

impl Manifest {
    fn read(db: &Connection, target: &TransferTarget) -> Result<Self, String> {
        let row = match target {
            TransferTarget::History { row, .. } => *row,
            TransferTarget::Queued(id) => {
                let exists = |sql| db.query_row(sql, [id], |_| Ok(())).optional().map_err(err);
                if exists("SELECT 1 FROM queue WHERE id=?")?.is_none() {
                    return Err(CHANGED.into());
                }
                if exists("SELECT 1 FROM folders WHERE id=?")?.is_some() {
                    Past::Folder(*id)
                } else {
                    let file = db
                        .query_row(
                            "SELECT transfer FROM transfer_outputs WHERE job=? ORDER BY transfer DESC LIMIT 1",
                            [id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(err)?;
                    let Some(file) = file else { return Ok(Self::default()) };
                    Past::File(file)
                }
            }
        };
        let (sql, id) = match row {
            Past::Folder(id) => ("SELECT name,path,entry,id FROM folders WHERE id=?", id),
            Past::File(id) => (
                "SELECT h.name,h.path,h.entry,o.job FROM history h
                LEFT JOIN transfer_outputs o ON o.transfer=h.rowid WHERE h.rowid=? AND h.folder IS NULL",
                id,
            ),
        };
        let (name, path, entry, job) = db
            .query_row(sql, [id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.map(PathBuf::from),
                    r.get(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })
            .optional()
            .map_err(err)?
            .ok_or(CHANGED)?;
        if let TransferTarget::History { name: shown, path: old, .. } = target {
            if shown != &name
                || old != &path
                || db
                    .query_row("SELECT EXISTS(SELECT 1 FROM queue WHERE id=?)", [job], |r| r.get::<_, bool>(0))
                    .map_err(err)?
            {
                return Err(CHANGED.into());
            }
        }
        let filter = match row {
            Past::Folder(_) => "h.folder=?",
            Past::File(_) => "h.rowid=?",
        };
        let mut stmt = db
            .prepare(&format!(
                "SELECT h.rowid,h.path,h.size,o.digest,h.file FROM history h
            LEFT JOIN transfer_outputs o ON o.transfer=h.rowid
            WHERE {filter} AND h.error IS NULL AND h.path IS NOT NULL ORDER BY h.rowid"
            ))
            .map_err(err)?;
        let outputs = stmt
            .query_map([id], |r| {
                Ok(Output {
                    id: r.get(0)?,
                    path: PathBuf::from(r.get::<_, String>(1)?),
                    size: r.get::<_, i64>(2)? as u64,
                    digest: r.get(3)?,
                    member: r.get(4)?,
                })
            })
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?;
        Ok(Self { row: Some(row), path, entry, outputs })
    }

    fn forget(&self, db: &Connection) -> rusqlite::Result<()> {
        match self.row {
            Some(Past::File(id)) => {
                db.execute("DELETE FROM history WHERE rowid=?", [id])?;
            }
            Some(Past::Folder(id)) => {
                db.execute("DELETE FROM history WHERE folder=?", [id])?;
                db.execute("DELETE FROM folders WHERE id=?", [id])?;
            }
            None => (),
        }
        Ok(())
    }

    /// History records the whole folder even for a selective download. Only
    /// withdraw members actually saved by this job, including already missing outputs.
    fn seeds(&self, node: &Nova) -> Result<Option<(Vec<u8>, Vec<u64>)>, String> {
        if self.outputs.is_empty() || !crate::torrent::ledger::path(&node.profile).is_file() {
            return Ok(None);
        }
        let Some(hit) = read_entry(self.entry.clone()) else { return Ok(None) };
        let Some(value) = &hit.file.source else { return Ok(None) };
        let source = crate::entry::Source::from_json(value)?;
        let Some(t) = source.torrent() else { return Ok(None) };
        let numbers = if let Some(n) = t.file {
            vec![n]
        } else {
            let saved: BTreeSet<_> = self.outputs.iter().filter_map(|o| o.member.as_deref()).collect();
            node.folder_files(&hit)?
                .into_iter()
                .filter(|m| saved.contains(m.path.as_str()))
                .filter_map(|m| m.file)
                .collect()
        };
        Ok((!numbers.is_empty()).then(|| (t.infohash.to_vec(), numbers)))
    }

    /// Older downloads predate transfer_outputs. Use their original index entries to check them.
    fn legacy_hashes(&self, node: &Nova) -> Result<HashMap<String, String>, String> {
        let mut hashes = HashMap::new();
        if self.outputs.iter().all(|o| o.digest.is_some()) {
            return Ok(hashes);
        }
        let Some(hit) = read_entry(self.entry.clone()) else { return Ok(hashes) };
        let mut add = |file: FileEntry| {
            if let Some(hash) =
                file.plain.clone().or_else(|| file.root.clone()).or_else(|| node.torrent_copy(&file).map(hex::encode))
            {
                hashes.insert(file.path.unwrap_or_default(), hash);
            }
        };
        if hit.file.is_folder() {
            for member in node.folder_files(&hit)? {
                add(hit.file.member(&member));
            }
        } else {
            add(hit.file);
        }
        Ok(hashes)
    }
}

fn at(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{} — {error}", path.display())
}

fn verify(
    file: &Output,
    root: &Path,
    legacy: &HashMap<String, String>,
    deleting: bool,
    moving: &mut Moving,
) -> Result<Option<crate::files::Hash>, String> {
    let path = &file.path;
    let relative = path.strip_prefix(root).map_err(|_| CHANGED)?;
    if !path.is_absolute()
        || !relative.components().all(|part| matches!(part, Component::Normal(_)))
        || relative.as_os_str().is_empty()
    {
        return Err(CHANGED.into());
    }
    for parent in path.ancestors().skip(1).take_while(|p| p.starts_with(root)) {
        if parent.is_symlink() {
            return Err(at(parent, "The folder is a symbolic link."));
        }
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if deleting && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(at(path, e)),
    };
    let changed = || at(path, "This file has changed since it was downloaded. Nova left it in place.");
    if !meta.is_file() || meta.len() != file.size {
        return Err(changed());
    }
    let expected = file
        .digest
        .as_ref()
        .or_else(|| legacy.get(file.member.as_deref().unwrap_or_default()))
        .and_then(|h| parse_hash(h))
        .ok_or_else(|| at(path, "Nova could not verify that this is the downloaded file."))?;
    let mut hash = blake3::Hasher::new();
    let mut input = fs::File::open(path).map_err(|e| at(path, e))?;
    let read = moving.hash(&mut input, &mut hash);
    moving.check().map_err(err)?;
    read.map_err(|e| at(path, e))?;
    if hash.finalize().as_bytes() != &expected {
        return Err(changed());
    }
    Ok(Some(expected))
}

/// Copy only allocated regions of a sparse NTFS download. Fall back to
/// ordinary copying when either volume lacks sparse-file support.
#[cfg(windows)]
fn sparse_copy(input: &mut fs::File, output: &mut fs::File, moving: &mut Moving) -> std::io::Result<bool> {
    use std::io::{self, Seek, SeekFrom};
    use std::mem::{size_of, size_of_val};
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use windows_sys::Win32::{
        Foundation::ERROR_MORE_DATA,
        Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE,
        System::{
            Ioctl::{FILE_ALLOCATED_RANGE_BUFFER as Range, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE},
            IO::DeviceIoControl,
        },
    };
    let meta = input.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE == 0 {
        return Ok(false);
    }
    let mut used = 0;
    // SAFETY: Both handles are open for synchronous I/O and the buffers
    // below live through each call, with lengths expressed in bytes.
    if unsafe {
        DeviceIoControl(
            output.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut used,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Ok(false);
    }
    let end = meta.file_size() as i64;
    let mut offset = 0;
    let mut ranges = [Range::default(); 256];
    while offset < end {
        let query = Range { FileOffset: offset, Length: end - offset };
        let done = unsafe {
            DeviceIoControl(
                input.as_raw_handle(),
                FSCTL_QUERY_ALLOCATED_RANGES,
                std::ptr::from_ref(&query).cast(),
                size_of::<Range>() as u32,
                ranges.as_mut_ptr().cast(),
                size_of_val(&ranges) as u32,
                &mut used,
                std::ptr::null_mut(),
            )
        } != 0;
        if !done {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) || used == 0 {
                if offset == 0 {
                    return Ok(false);
                }
                return Err(error);
            }
        }
        for range in &ranges[..used as usize / size_of::<Range>()] {
            let start = range.FileOffset;
            let next = start.saturating_add(range.Length).min(end);
            if start < offset || next <= start {
                return Err(io::ErrorKind::InvalidData.into());
            }
            input.seek(SeekFrom::Start(start as u64))?;
            output.seek(SeekFrom::Start(start as u64))?;
            let len = (next - start) as u64;
            // What has no data counts as copied.
            moving.add((start - offset) as u64)?;
            if moving.copy(input, output, len)? != len {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            offset = next;
        }
        if done {
            break;
        }
    }
    moving.add((end - offset) as u64)?;
    output.set_len(end as u64)?;
    Ok(true)
}

fn copy(input: &mut fs::File, output: &mut fs::File, moving: &mut Moving) -> Result<(), String> {
    #[cfg(windows)]
    if sparse_copy(input, output, moving).map_err(err)? {
        return Ok(());
    }
    moving.copy(input, output, u64::MAX).map(|_| ()).map_err(err)
}

/// Whether files reach a folder by a link, which copies no data.
fn links(source: &Path, folder: &Path) -> bool {
    tempfile::Builder::new().make_in(folder, |path| fs::hard_link(source, path)).is_ok()
}

/// Never overwrite a destination. Linking works within a volume, copying also works across volumes.
pub(super) fn stage(source: &Path, destination: &Path, moving: &mut Moving) -> Result<(), String> {
    if let Err(e) = fs::hard_link(source, destination) {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(at(destination, e));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(destination.parent().ok_or(CHANGED)?).map_err(err)?;
        let mut input = fs::File::open(source).map_err(err)?;
        copy(&mut input, tmp.as_file_mut(), moving)?;
        tmp.as_file().sync_all().map_err(err)?;
        tmp.persist_noclobber(destination).map_err(|e| at(destination, e.error))?;
    }
    Ok(())
}

pub(crate) fn migrate_partial(old: &Path, path: &Path) -> Result<(), String> {
    if path.metadata().map_err(err)?.len() != 0 || !old.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Ok(());
    }
    if old.parent().is_some_and(Path::is_symlink) {
        return Err(CHANGED.into());
    }
    let mut input = fs::File::open(old).map_err(err)?;
    input.try_lock().map_err(err)?;
    let mut output = fs::File::options().write(true).open(path).map_err(err)?;
    output.try_lock().map_err(err)?;
    Moving::unseen(|moving| copy(&mut input, &mut output, moving))?;
    output.sync_all().map_err(err)?;
    drop(input);
    fs::remove_file(old).map_err(err)
}

impl super::Party<'_> {
    // Negative ordinals distinguish native and Usenet data from torrent members.
    pub(crate) fn native_partial(
        &self,
        node: &Nova,
        hash: &crate::files::Hash,
        number: i64,
    ) -> Result<PathBuf, String> {
        let mut db = node.history_db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
        let mut reserved = Vec::new();
        let path = self.reserve(&tx, hash, number, &self.rows[self.row], &mut reserved)?;
        for tmp in reserved {
            tmp.keep().map_err(err)?;
        }
        tx.commit().map_err(err)?;
        migrate_partial(
            &node.files.object(hash).with_extension(if number == -1 { "download" } else { "usenet" }),
            &path,
        )?;
        Ok(path)
    }

    fn reserve(
        &self,
        tx: &Connection,
        hash: &[u8],
        number: i64,
        file: &FileEntry,
        reserved: &mut Vec<tempfile::TempPath>,
    ) -> Result<PathBuf, String> {
        let base = std::path::absolute(self.destination).map_err(err)?;
        fs::create_dir_all(&base).map_err(err)?;
        let old = tx
            .query_row(
                "SELECT base,relative,identity FROM torrent_partials WHERE hash=? AND number=?",
                params![hash, number],
                |r| {
                    Ok((
                        PathBuf::from(r.get::<_, String>(0)?),
                        PathBuf::from(r.get::<_, String>(1)?),
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(err)?;
        if let Some((dir, relative, expected)) = old {
            let path = checked_partial(&dir, &relative)?;
            if path.try_exists().map_err(err)? {
                check_identity(&path, &expected)?;
                tx.execute(
                    "UPDATE torrent_partials SET job=? WHERE hash=? AND number=?",
                    params![self.job, hash, number],
                )
                .map_err(err)?;
                return Ok(path);
            }
        }
        let dir = base.join(self.root).join(super::member_folder(file));
        create_inside(&base, &dir)?;
        let prefix = format!("{}.", super::safe_file_name(&file.name));
        let tmp = tempfile::Builder::new().prefix(&prefix).suffix(".nova-part").tempfile_in(dir).map_err(err)?;
        let path = tmp.path().to_owned();
        let relative = path.strip_prefix(&base).map_err(err)?;
        tx.execute(
            "INSERT OR REPLACE INTO torrent_partials(hash,number,job,base,relative,identity) VALUES(?,?,?,?,?,?)",
            params![
                hash,
                number,
                self.job,
                base.to_str().ok_or(CHANGED)?,
                relative.to_str().ok_or(CHANGED)?,
                identity(tmp.as_file(), false)?
            ],
        )
        .map_err(err)?;

        reserved.push(tmp.into_temp_path());
        Ok(path)
    }

    /// Reserve paths before librqbit opens any files. Reuse the same partial
    /// across restarts, even when a retry was given a fresh queue ID.
    pub(crate) fn partials(
        &self,
        node: &Nova,
        torrent: &crate::entry::TorrentSource,
        layout: &crate::torrent::pieces::Layout,
        info: Option<&[u8]>,
    ) -> Result<crate::torrent::Partials, String> {
        let hash = &torrent.infohash[..];
        let cache = node.directory().join(crate::torrent::TORRENTS_DIR).join(hex::encode(hash));
        let legacy = info.filter(|_| cache.is_dir()).map(crate::bencode::parse_info).transpose()?;
        let mut db = node.history_db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
        let mut paths = HashMap::new();
        let mut migrations = vec![];
        let mut reserved = Vec::new();
        let others = info.into_iter().flat_map(|_| self.pending.iter().copied());
        for i in std::iter::once(self.row).chain(others) {
            if self.kept[i].is_some() {
                continue;
            }
            let file = &self.rows[i];
            let Some(source) = file.source.as_ref().and_then(|s| crate::entry::Source::from_json(s).ok()) else {
                continue;
            };
            let Some(t) = source.torrent().filter(|t| t.infohash == torrent.infohash) else { continue };
            let number = t.file()? as usize;
            layout.interval(number as u64, file.size)?;
            if paths.contains_key(&number) {
                continue;
            }
            let old = legacy
                .as_ref()
                .and_then(|l| l.files.get(number))
                .and_then(|f| crate::torrent::legacy_member(&cache, &f.path));
            let path = self.reserve(&tx, hash, number as i64, file, &mut reserved)?;
            if let Some(old) = old {
                migrations.push((old, path.clone()));
            }
            paths.insert(number, path);
        }
        for tmp in reserved {
            tmp.keep().map_err(err)?;
        }
        tx.commit().map_err(err)?;
        for (old, path) in migrations {
            migrate_partial(&old, &path)?;
        }
        let scratch = if info.is_some() {
            Some(std::sync::Arc::new(
                tempfile::Builder::new().prefix(".nova-boundary-").tempdir_in(self.destination).map_err(err)?,
            ))
        } else {
            None
        };
        Ok(crate::torrent::Partials(std::sync::Arc::new(paths), scratch))
    }
}

/// Unlike a finished output a partial changes constantly. Identify the
/// reserved file itself, so a replacement cannot be overwritten or deleted.
fn identity(file: &fs::File, staging: bool) -> Result<String, String> {
    #[cfg(windows)]
    let (volume, index, links) = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // The open file owns this handle throughout the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(err(std::io::Error::last_os_error()));
        }
        (
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            u64::from(info.nNumberOfLinks),
        )
    };
    #[cfg(unix)]
    let (volume, index, links) = {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().map_err(err)?;
        (meta.dev(), meta.ino(), meta.nlink())
    };
    if links > if staging { 2 } else { 1 } {
        return Err("The partial file has other hard links.".into());
    }
    Ok(format!("{volume:x}-{index:x}"))
}

fn check_identity(path: &Path, expected: &str) -> Result<(), String> {
    let file = fs::File::open(path).map_err(|e| at(path, e))?;
    if identity(&file, false)? != expected {
        return Err(at(path, CHANGED));
    }
    Ok(())
}

impl Nova {
    pub(crate) fn partial_file(&self, source: &crate::entry::TorrentSource) -> Option<PathBuf> {
        let db = self.history_db().ok()?;
        owned_partial(&db, &source.infohash, source.file? as i64)
    }

    pub(super) fn finish_partial(&self, source: &crate::entry::TorrentSource, number: u64) {
        self.finish_reserved(&source.infohash, number as i64)
    }

    pub(super) fn finish_reserved(&self, hash: &[u8], number: i64) {
        let Ok(db) = self.history_db() else { return };
        // Usually placement has consumed the partial already. A different
        // source can finish first, leaving a reserved placeholder behind.
        if let Some(path) = owned_partial(&db, hash, number) {
            if fs::remove_file(path).is_err() {
                return;
            }
        }
        let _ = db.execute("DELETE FROM torrent_partials WHERE hash=? AND number=?", params![hash, number]);
    }
}

pub(super) fn owned_partial(db: &Connection, hash: &[u8], number: i64) -> Option<PathBuf> {
    let (base, relative, expected) = db
        .query_row(
            "SELECT base,relative,identity FROM torrent_partials WHERE hash=? AND number=?",
            params![hash, number],
            |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    PathBuf::from(r.get::<_, String>(1)?),
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .ok()?;
    let path = checked_partial(&base, &relative).ok()?;
    check_identity(&path, &expected).ok()?;
    Some(path)
}

type PartialRow = (Vec<u8>, PathBuf, PathBuf, String);

/// The swarm, folder, relative path and identity of each unfinished file of a download.
fn partial_rows(db: &Connection, job: i64) -> Result<Vec<PartialRow>, String> {
    let mut query = db.prepare("SELECT hash,base,relative,identity FROM torrent_partials WHERE job=?").map_err(err)?;
    let read = |r: &rusqlite::Row| {
        let path = |i| r.get::<_, String>(i).map(PathBuf::from);
        Ok((r.get(0)?, path(1)?, path(2)?, r.get(3)?))
    };
    let rows = query.query_map([job], read).map_err(err)?.collect::<Result<_, _>>();
    rows.map_err(err)
}

fn checked_partial(base: &Path, relative: &Path) -> Result<PathBuf, String> {
    if !base.is_absolute()
        || relative.extension().and_then(|s| s.to_str()) != Some("nova-part")
        || !relative.components().all(|p| matches!(p, Component::Normal(_)))
    {
        return Err(CHANGED.into());
    }
    let path = base.join(relative);
    if path.ancestors().take_while(|p| p.starts_with(base)).any(Path::is_symlink) {
        return Err(at(&path, "The partial path contains a symbolic link."));
    }
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if !meta.is_file() {
            return Err(at(&path, CHANGED));
        }
    }
    Ok(path)
}

fn create_inside(base: &Path, path: &Path) -> Result<(), String> {
    let mut dir = base.to_owned();
    for part in path.strip_prefix(base).map_err(|_| CHANGED)?.components() {
        let Component::Normal(name) = part else { return Err(CHANGED.into()) };
        dir.push(name);
        match fs::create_dir(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && !dir.is_symlink() && dir.is_dir() => (),
            Err(e) => return Err(at(&dir, e)),
        }
    }
    Ok(())
}

fn saved(db: &Connection, row: Past, old: &Path, new: Option<&Path>) -> rusqlite::Result<()> {
    // Different indexes can have folders with the same name and destination.
    let (id, key) = match row {
        Past::File(id) => (id, "SELECT key FROM history WHERE rowid=?1"),
        Past::Folder(id) => (id, "SELECT key FROM folders WHERE id=?1"),
    };
    let old = old.to_string_lossy();
    if let Some(path) = new {
        db.prepare_cached(&format!("UPDATE saved_files SET path=?3 WHERE key=({key}) AND path=?2"))?
            .execute(params![id, old, path.to_string_lossy()])?;
    } else {
        db.prepare_cached(&format!("DELETE FROM saved_files WHERE key=({key}) AND path=?2"))?
            .execute(params![id, old])?;
    }
    Ok(())
}

impl Nova {
    /// Find a single completed download by its recorded path. Folder members
    /// must be managed from the folder, and ambiguous names need a row selection.
    pub fn transfer_at(&self, path: &Path) -> Result<TransferTarget, String> {
        let path = std::path::absolute(path).map_err(err)?;
        let db = self.history_db()?;
        let mut find = db
            .prepare(
                "SELECT name,rowid,0 FROM history WHERE folder IS NULL AND path=?1
             UNION ALL SELECT name,id,1 FROM folders WHERE path=?1 LIMIT 2",
            )
            .map_err(err)?;
        let mut rows = find.query([path.to_string_lossy()]).map_err(err)?;
        let row = rows.next().map_err(err)?.ok_or("No transfer has this saved file or folder path.")?;
        let name = row.get(0).map_err(err)?;
        let id = row.get(1).map_err(err)?;
        let row = if row.get::<_, bool>(2).map_err(err)? { Past::Folder(id) } else { Past::File(id) };
        if rows.next().map_err(err)?.is_some() {
            return Err("More than one transfer has this path. Select the transfer in the desktop client.".into());
        }
        Ok(TransferTarget::History { row, name, path: Some(path) })
    }

    /// Apply an edit only to the selected transfer and the output files it created.
    pub fn change_transfer(&self, target: &TransferTarget, change: &TransferChange) -> Result<(), String> {
        self.change_transfer_with_progress(target, change, &DownloadCancel::new(), &mut |_, _| {})
    }

    /// Reports how much of the data was checked and copied. Once cancelled, everything stays where it was.
    pub fn change_transfer_with_progress(
        &self,
        target: &TransferTarget,
        change: &TransferChange,
        cancel: &DownloadCancel,
        report: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        let mut moving = Moving::new(cancel, report);
        moving.check().map_err(err)?;
        let mut db = self.history_db()?;
        let plan = Manifest::read(&db, target)?;
        let folder = matches!(plan.row, Some(Past::Folder(_)));
        let deleting = matches!(change, TransferChange::Delete { .. });
        let seeds = if deleting { plan.seeds(self)? } else { None };
        let base = match change {
            TransferChange::SetLocation(path) => {
                if !path.is_absolute() || !path.is_dir() {
                    return Err(at(path, "Choose an existing folder."));
                }
                Some(path.as_path())
            }
            _ => None,
        };
        let mut files = Vec::new();
        let mut dirs = BTreeSet::new();
        let mut new_root = None;
        if let (TransferTarget::Queued(job), Some(base)) = (target, base) {
            let mut linked = None;
            for (_, old, relative, _) in partial_rows(&db, *job)?.into_iter().filter(|(_, old, ..)| old != base) {
                let path = old.join(relative);
                let Ok(meta) = path.symlink_metadata() else { continue };
                if !*linked.get_or_insert_with(|| links(&path, base)) {
                    moving.expect(meta.len());
                }
            }
        }
        if !matches!(change, TransferChange::Delete { files: false }) {
            if let Some(path) = &plan.path {
                let parent = path.parent().ok_or(CHANGED)?;
                let root = if folder { path.as_path() } else { parent };
                if let Some(base) = base {
                    if parent == base {
                        return Ok(());
                    }
                    if folder
                        && path.exists()
                        && base.canonicalize().map_err(err)?.starts_with(path.canonicalize().map_err(err)?)
                    {
                        return Err("Choose a destination outside the folder being moved.".into());
                    }
                    new_root = Some(if folder { base.join(path.file_name().ok_or(CHANGED)?) } else { base.to_owned() });
                }
                // Each file is read once to check it, and again to copy it to another drive.
                let linked = base.zip(plan.outputs.first()).is_none_or(|(base, file)| links(&file.path, base));
                let size: u64 = plan.outputs.iter().map(|file| file.size).sum();
                moving.expect(if linked { size } else { size * 2 });
                let legacy = plan.legacy_hashes(self)?;
                for file in &plan.outputs {
                    let verified = verify(file, root, &legacy, deleting, &mut moving)?;
                    let relative = file.path.strip_prefix(root).map_err(|_| CHANGED)?;
                    let dest = new_root.as_ref().map(|dir| dir.join(relative));
                    if folder {
                        dirs.extend(
                            file.path.ancestors().skip(1).take_while(|p| p.starts_with(root)).map(Path::to_owned),
                        );
                    }
                    files.push((file, dest, verified));
                }
            } else if !deleting && matches!(target, TransferTarget::History { .. }) {
                return Err("This transfer has no downloaded file.".into());
            }
        }
        // Stop writes before changing paths. A second transfer can still
        // have the same swarm open, even after this worker was stopped.
        let mut partials = Vec::new();
        if let TransferTarget::Queued(job) = target {
            if !matches!(change, TransferChange::Delete { files: false }) {
                let active = self.bridge.downloading();
                for (hash, old, relative, expected) in partial_rows(&db, *job)? {
                    if active.contains(&hash) {
                        return Err("Another transfer is using these torrent files.".into());
                    }
                    let from = checked_partial(&old, &relative)?;
                    if !from.try_exists().map_err(err)? || base == Some(old.as_path()) {
                        continue;
                    }
                    check_identity(&from, &expected)?;
                    let to = base.map(|dir| dir.join(relative));
                    dirs.extend(
                        from.ancestors().skip(1).take_while(|p| p.starts_with(&old) && *p != old).map(Path::to_owned),
                    );
                    partials.push((from, to));
                }
            }
        }
        // Leave originals in place until every destination exists and the new paths commit.
        let mut staged = Vec::new();
        let result = (|| -> Result<(), String> {
            if let Some(base) = base {
                for (source, dest) in &partials {
                    let dest = dest.as_ref().ok_or(CHANGED)?;
                    create_inside(base, dest.parent().ok_or(CHANGED)?)?;
                    stage(source, dest, &mut moving)?;
                    staged.push(dest);
                }
                for (file, dest, _) in &files {
                    let dest = dest.as_ref().ok_or(CHANGED)?;
                    create_inside(base, dest.parent().ok_or(CHANGED)?)?;
                    stage(&file.path, dest, &mut moving)?;
                    staged.push(dest);
                }
            }
            moving.check().map_err(err)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(err)?;
            if plan != Manifest::read(&tx, target)? {
                return Err(CHANGED.into());
            }
            // Keep the history and output paths available for retry if withdrawing fails.
            if let Some((hash, numbers)) = &seeds {
                self.withdraw_seed(hash, Some(numbers))?;
            }
            for (file, dest, verified) in &files {
                saved(&tx, Past::File(file.id), &file.path, dest.as_deref()).map_err(err)?;
                if let Some(dest) = dest {
                    tx.execute("UPDATE history SET path=? WHERE rowid=?", params![dest.to_string_lossy(), file.id])
                        .map_err(err)?;
                } else if verified.is_some() {
                    fs::remove_file(&file.path).map_err(|e| at(&file.path, e))?;
                }
            }
            if let (Some(Past::Folder(id)), Some(root)) = (plan.row, &plan.path) {
                if !matches!(change, TransferChange::Delete { files: false }) {
                    saved(&tx, Past::Folder(id), root, new_root.as_deref()).map_err(err)?;
                    if let Some(path) = &new_root {
                        tx.execute("UPDATE folders SET path=? WHERE id=?", params![path.to_string_lossy(), id])
                            .map_err(err)?;
                    }
                }
            }
            if deleting {
                plan.forget(&tx).map_err(err)?;
            }
            if let TransferTarget::Queued(id) = target {
                if let Some(path) = base {
                    for (_, to) in &partials {
                        let to = to.as_ref().ok_or(CHANGED)?;
                        let relative = to.strip_prefix(path).map_err(err)?;
                        let key = identity(&fs::File::open(to).map_err(err)?, true)?;
                        if tx
                            .execute(
                                "UPDATE torrent_partials SET base=?,identity=? WHERE job=? AND relative=?",
                                params![path.to_string_lossy(), key, id, relative.to_string_lossy()],
                            )
                            .map_err(err)?
                            != 1
                        {
                            return Err(CHANGED.into());
                        }
                    }
                    tx.execute("UPDATE queue SET folder=? WHERE id=?", params![path.to_string_lossy(), id])
                        .map_err(err)?;
                    tx.execute("DELETE FROM history WHERE error=? AND rowid IN (SELECT transfer FROM transfer_outputs WHERE job=?)",
                        params![DOWNLOAD_CANCELLED, id]).map_err(err)?;
                } else {
                    tx.execute("DELETE FROM torrent_partials WHERE job=?", [id]).map_err(err)?;
                    tx.execute("DELETE FROM queue WHERE id=?", [id]).map_err(err)?;
                }
            }
            tx.commit().map_err(err)
        })();
        if let Err(e) = result {
            for path in staged {
                let _ = fs::remove_file(path);
            }
            return Err(e);
        }
        for (path, _) in partials {
            fs::remove_file(&path).map_err(|e| at(&path, e))?;
        }
        let scopes = self.scopes();
        for (file, dest, verified) in files {
            if let Some(hash) = verified.or_else(|| file.digest.as_deref().and_then(parse_hash)) {
                for node in &scopes {
                    node.files.change_location(&hash, &file.path, dest.as_deref()).map_err(err)?;
                }
            }
            if !deleting {
                fs::remove_file(&file.path)
                    .map_err(|e| at(&file.path, format!("Moved, but the original could not be removed. {e}")))?;
            }
        }
        // Remove only empty directories. Other files in the same download folder stay put.
        for dir in dirs.into_iter().rev() {
            let _ = fs::remove_dir(dir);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DownloadCancel, Hit, Turn};

    fn album(node: &Nova, dir: &Path) -> Hit {
        let id = node.create_index("Music").unwrap().id;
        let input = dir.join("Album");
        fs::create_dir_all(input.join("Disc")).unwrap();
        fs::write(input.join("Disc/one.txt"), "one").unwrap();
        fs::write(input.join("Disc/two.txt"), "two").unwrap();
        fs::write(input.join("notes.txt"), "notes").unwrap();
        node.add_files(&id, &[input], &Default::default()).unwrap();
        node.file(&id, 1).unwrap()
    }

    fn target(node: &Nova, path: &Path) -> TransferTarget {
        TransferTarget::History {
            name: "Album".into(),
            row: node.history_order().unwrap()[0],
            path: Some(path.to_owned()),
        }
    }

    #[test]
    fn moving_then_deleting_a_folder_uses_only_its_owned_files() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Nova::open(tmp.path().join("node")).unwrap();
        let hit = album(&node, tmp.path());
        let old = tmp.path().join("out");
        let new = tmp.path().join("new");
        fs::create_dir(&new).unwrap();
        node.download(&hit, &[], Some(&old), |_| {}).unwrap();
        let at_old = target(&node, &old.join("Album"));
        fs::write(old.join("Album/Disc/unrelated"), b"keep").unwrap();
        let db = node.history_db().unwrap();
        // A history from before Set location can be moved as well.
        db.execute("DELETE FROM transfer_outputs", []).unwrap();
        node.change_transfer(&at_old, &TransferChange::SetLocation(new.clone())).unwrap();
        assert_eq!(fs::read(old.join("Album/Disc/unrelated")).unwrap(), b"keep");
        assert!(!old.join("Album/Disc/one.txt").exists());
        assert_eq!(fs::read(new.join("Album/Disc/two.txt")).unwrap(), b"two");
        assert!(node.history().unwrap().iter().all(|t| t.path.as_ref().unwrap().starts_with(&new)));
        let mut hits: Vec<_> =
            node.folder_files(&hit).unwrap().iter().map(|f| Hit { file: hit.file.member(f), ..hit.clone() }).collect();
        hits.push(hit);
        assert!(node.download_paths(&hits).unwrap().iter().all(|p| p.as_ref().unwrap().starts_with(&new)));
        let delete = TransferChange::Delete { files: true };
        assert!(node.change_transfer(&at_old, &delete).is_err());
        let here = target(&node, &new.join("Album"));
        fs::write(new.join("Album/leave-me"), "keep").unwrap();
        node.change_transfer(&here, &delete).unwrap();
        assert!(!new.join("Album/Disc").exists());
        assert!(!new.join("Album/notes.txt").exists());
        assert_eq!(fs::read(new.join("Album/leave-me")).unwrap(), b"keep");
        assert_eq!(fs::read(tmp.path().join("Album/Disc/one.txt")).unwrap(), b"one");
        assert!(node.download_paths(&hits).unwrap().iter().all(Option::is_none));
        assert!(node.history_order().unwrap().is_empty() && node.history().unwrap().is_empty());
    }

    #[test]
    fn a_move_reports_what_it_checks_and_copies_and_can_be_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let other = tempfile::tempdir_in("/dev/shm").unwrap();
        #[cfg(not(target_os = "linux"))]
        let other = tempfile::tempdir().unwrap();
        let node = Nova::open(tmp.path().join("node")).unwrap();
        let id = node.create_index("Films").unwrap().id;
        let input = tmp.path().join("Album");
        fs::create_dir(&input).unwrap();
        for (name, size) in [("film", 11 << 20), ("notes", 5)] {
            fs::write(input.join(name), (0..size).map(|i: u32| (i / 7) as u8).collect::<Vec<_>>()).unwrap();
        }
        node.add_files(&id, &[input], &Default::default()).unwrap();
        let hit = node.file(&id, 1).unwrap();
        let paths = node.download(&hit, &[], Some(&tmp.path().join("out")), |_| {}).unwrap();
        let size = (11 << 20) + 5;
        let go = |from: &Path, to: &Path, stop_at: u64| {
            let (cancel, mut seen) = (DownloadCancel::new(), vec![]);
            let change = TransferChange::SetLocation(to.to_owned());
            let result = node.change_transfer_with_progress(
                &target(&node, &from.join("Album")),
                &change,
                &cancel,
                &mut |n, of| {
                    seen.push((n, of));
                    if n >= stop_at {
                        cancel.cancel();
                    }
                },
            );
            assert!(!seen.is_empty() && seen.is_sorted(), "{seen:?}");
            (result, *seen.last().unwrap())
        };
        let empty =
            |dir: &Path| fs::read_dir(dir).unwrap().flatten().all(|e| fs::read_dir(e.path()).unwrap().next().is_none());
        let (out, new) = (tmp.path().join("out"), tmp.path().join("new"));
        fs::create_dir(&new).unwrap();
        // On the same drive files are only checked.
        assert_eq!(go(&out, &new, u64::MAX), (Ok(()), (size, size)));
        assert_eq!(go(&new, &out, u64::MAX), (Ok(()), (size, size)));
        let copies = !links(&paths[0], other.path());
        assert!(copies || !cfg!(target_os = "linux"));
        let total = if copies { size * 2 } else { size };
        // While it checks the files, and in the middle of the copy.
        for stop in [1, total * 3 / 4] {
            let (result, last) = go(&out, other.path(), stop);
            assert_eq!(result.unwrap_err(), DOWNLOAD_CANCELLED);
            assert!(last.0 >= stop && last.0 < total && last.1 == total);
            assert!(empty(other.path()) && paths.iter().all(|p| p.is_file()));
        }
        assert_eq!(go(&out, other.path(), u64::MAX), (Ok(()), (total, total)));
        assert!(paths.iter().all(|p| !p.exists()));
        let moved = other.path().join("Album/film");
        assert_eq!(fs::read(moved).unwrap(), fs::read(tmp.path().join("Album/film")).unwrap());
    }

    #[test]
    fn collisions_changed_files_and_linked_directories_leave_the_originals_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Nova::open(tmp.path().join("node")).unwrap();
        let hit = album(&node, tmp.path());
        let old = tmp.path().join("out");
        let new = tmp.path().join("new");
        let paths = node.download(&hit, &[], Some(&old), |_| {}).unwrap();
        let row = target(&node, &old.join("Album"));
        let to = TransferChange::SetLocation(new.clone());
        let conflict = new.join(paths.last().unwrap().strip_prefix(&old).unwrap());
        fs::create_dir_all(conflict.parent().unwrap()).unwrap();
        fs::write(&conflict, "mine").unwrap();
        assert!(node.change_transfer(&row, &to).is_err());
        assert_eq!(fs::read(&conflict).unwrap(), b"mine");
        assert!(paths.iter().all(|p| p.exists()));
        assert!(!new.join(paths[0].strip_prefix(&old).unwrap()).exists());
        assert!(node.history().unwrap().iter().all(|t| t.path.as_ref().unwrap().starts_with(&old)));
        let delete = TransferChange::Delete { files: true };
        fs::write(old.join("Album/Disc/two.txt"), "new").unwrap();
        assert!(node.change_transfer(&row, &delete).is_err());
        assert!(paths.iter().all(|p| p.exists()));
        #[cfg(unix)]
        {
            fs::rename(old.join("Album/Disc"), old.join("saved")).unwrap();
            std::os::unix::fs::symlink(tmp.path().join("Album/Disc"), old.join("Album/Disc")).unwrap();
            assert!(node.change_transfer(&row, &delete).is_err());
            assert!(paths.iter().all(|p| p.exists()));
        }
        node.change_transfer(&row, &TransferChange::Delete { files: false }).unwrap();
        assert!(paths.iter().all(|p| p.exists()));
        assert!(node.history().unwrap().is_empty());
    }

    #[test]
    fn moving_an_incomplete_folder_resumes_in_the_new_directory_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let node = Nova::open(&profile).unwrap();
        let hit = album(&node, tmp.path());
        let old = tmp.path().join("out");
        let new = tmp.path().join("new");
        fs::create_dir(&new).unwrap();
        let item = node.enqueue(&hit, &[], Some(&old), "saved".into());
        let cancel = DownloadCancel::new();
        let first = node.download_queued(
            &item,
            &cancel,
            |_, pending| {
                if pending.len() < 3 {
                    return Err("paused".into());
                }
                Ok(Turn::new(*pending.first().unwrap(), cancel.clone()))
            },
            |_| {},
            |_, _| {},
        );
        assert_eq!(first.unwrap_err(), "paused");
        assert_eq!(node.history().unwrap().len(), 1);
        node.change_transfer(&TransferTarget::Queued(item.id), &TransferChange::SetLocation(new.clone())).unwrap();
        drop(node);
        let node = Nova::open(&profile).unwrap();
        let resume = node.queued().unwrap().pop().unwrap();
        assert!(resume.resumed && resume.id == item.id && resume.state == "saved");
        assert_eq!(resume.folder.as_ref(), Some(&new));
        let paths = node
            .download_queued(
                &resume,
                &cancel,
                |_, pending| Ok(Turn::new(*pending.first().unwrap(), cancel.clone())),
                |_| {},
                |_, _| {},
            )
            .unwrap();
        assert_eq!(paths.len(), 3);
        assert!(paths.iter().all(|p| p.starts_with(&new) && p.exists()));
        assert_eq!(node.history().unwrap().len(), 3);
        assert!(!old.join("Album").exists());
        node.change_transfer(&TransferTarget::Queued(item.id), &TransferChange::Delete { files: true }).unwrap();
        assert!(node.queued().unwrap().is_empty() && node.history().unwrap().is_empty());
        assert!(!new.join("Album").exists());
    }
}
