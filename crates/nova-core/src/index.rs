use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use serde_json::{Map, Value};

use crate::access::Marks;
use crate::entry::Source;
use crate::files::Hash;
use crate::protocol::SIGN_CONTEXT;

const TRUSTED_FILE: &str = "trusted_signers.json";
const MANIFEST_KIND: &str = "index";
pub const MANIFEST: u8 = 2;

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Address of a folder's file list, stored apart from its entry.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Folder {
    pub count: u64,
    /// Length of the list itself.
    pub size: u64,
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<String>,
    #[serde(skip)]
    pub words: String,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct FileEntry {
    /// IDs survive edits and are never reused.
    pub id: u64,
    pub name: String,
    pub root: Option<String>,
    pub size: u64,
    /// Plaintext hash for encrypted files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plain: Option<String>,
    pub added_at: u64,
    pub fields: Map<String, Value>,
    pub source: Option<Value>,
    /// Present for a folder. Its size is the sum of its files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Folder>,
    /// Location inside a folder, for one of its files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Another index, listed as an entry.
#[derive(Clone, Serialize, Debug, PartialEq)]
pub struct ListedIndex {
    pub index_id: String,
    pub version: String,
    pub name: String,
}

impl FileEntry {
    /// The index that this entry stands for.
    pub fn index(&self) -> Option<ListedIndex> {
        match Source::from_json(self.source.as_ref()?) {
            Ok(Source::Index(i)) => Some(ListedIndex {
                index_id: hex::encode(i.id),
                version: hex::encode(i.version),
                name: self.name.clone(),
            }),
            _ => None,
        }
    }
}

/// Whether a stored source is another index.
pub(crate) fn is_index(source: &str) -> bool {
    serde_json::from_str(source).is_ok_and(|s| matches!(Source::from_json(&s), Ok(Source::Index(_))))
}

/// At least one of root, source and files is required.
#[derive(Clone, Debug, PartialEq)]
pub struct NewFile {
    pub name: String,
    pub root: Option<Hash>,
    pub size: u64,
    pub plain: Option<Hash>,
    pub fields: Map<String, Value>,
    pub source: Option<Source>,
    pub files: Option<Folder>,
}

impl NewFile {
    pub fn native(name: &str, root: Hash, size: u64, fields: Map<String, Value>) -> Self {
        NewFile { name: name.to_string(), root: Some(root), size, plain: None, fields, source: None, files: None }
    }
}

#[derive(Clone, Copy, Serialize)]
pub struct IndexStats {
    pub file_count: u64,
    pub last_added_at: u64,
}

pub const MAX_INDEX_NAME_LEN: usize = 60;

#[derive(Clone, Debug, Serialize)]
pub struct IndexMeta {
    pub name: String,
    pub created_at: u64,
    pub encryption: Option<String>,
}

impl IndexMeta {
    pub(crate) fn encryption_mark(&self) -> Result<Option<Hash>, String> {
        let bad = "The index has a damaged encryption setting";
        self.encryption.as_deref().map(|s| crate::files::parse_hash(s).ok_or_else(|| bad.to_string())).transpose()
    }
}

pub fn validate_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the index a name.".into());
    }
    if name.contains(crate::is_deceptive) {
        return Err("Index names cannot contain control or text direction characters.".into());
    }
    if name.chars().count() > MAX_INDEX_NAME_LEN {
        return Err(format!("Index names are at most {MAX_INDEX_NAME_LEN} characters."));
    }
    Ok(name)
}

pub const SCHEMA_SQL: &str = include_str!("sqlite_schema.sql");
pub(crate) const SCHEMA_VERSION: &str = "9";

struct SchemaObject {
    kind: &'static str,
    name: String,
    sql: String,
}

fn normalize_sql(sql: &str) -> String {
    let joined = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim_end_matches(';').trim().to_string()
}

fn schema_objects() -> Vec<SchemaObject> {
    let mut statements: Vec<String> = Vec::new();
    for line in SCHEMA_SQL.lines() {
        if line.starts_with("--") {
            continue;
        }
        if line.starts_with("CREATE ") {
            statements.push(line.to_string());
        } else if let Some(current) = statements.last_mut() {
            current.push('\n');
            current.push_str(line);
        }
    }
    statements
        .iter()
        .map(|statement| {
            let sql = normalize_sql(statement);
            let mut words = sql.split(' ').skip(1);
            let kind = match words.next() {
                Some("VIRTUAL") => {
                    words.next();
                    "table"
                }
                Some("TABLE") => "table",
                Some("INDEX") => "index",
                Some("TRIGGER") => "trigger",
                other => panic!("unexpected schema statement {other:?}"),
            };
            let name = words.next().expect("object name").trim_end_matches('(').to_string();
            SchemaObject { kind, name, sql }
        })
        .collect()
}

fn is_implied_object(name: &str) -> bool {
    name.starts_with("sqlite_") || name.starts_with("files_fts_")
}

pub fn validate_schema(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn.prepare("SELECT type, name, sql FROM sqlite_master").map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)))
        .map_err(|e| e.to_string())?;
    let mut actual: HashMap<(String, String), Option<String>> = HashMap::new();
    for row in rows {
        let (kind, name, sql) = row.map_err(|e| e.to_string())?;
        actual.insert((kind, name), sql);
    }
    // Cache the expected schema. Revalidate each database on open.
    static EXPECTED: std::sync::OnceLock<Vec<SchemaObject>> = std::sync::OnceLock::new();
    for expected in EXPECTED.get_or_init(schema_objects) {
        let key = (expected.kind.to_string(), expected.name.clone());
        let Some(sql) = actual.remove(&key) else {
            return Err(format!("malformed index: missing {} {}", expected.kind, expected.name));
        };
        if sql.as_deref().map(normalize_sql).as_ref() != Some(&expected.sql) {
            return Err(format!("malformed index: {} {} does not match the schema", expected.kind, expected.name));
        }
        if expected.name == "meta" {
            let version: String = conn
                .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| r.get(0))
                .map_err(|_| "malformed index: missing schema version")?;
            if version != SCHEMA_VERSION {
                return Err(format!("Incompatible index. Found schema {version}, expected {SCHEMA_VERSION}."));
            }
        }
    }
    if let Some((kind, name)) = actual.keys().find(|(_, name)| !is_implied_object(name)) {
        return Err(format!("malformed index: unexpected {kind} {name}"));
    }
    Ok(())
}

pub(crate) fn open_ro(path: &Path) -> Result<Connection, String> {
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
    validate_schema(&conn)?;
    Ok(conn)
}

pub(crate) fn open_rw(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    validate_schema(&conn)?;
    Ok(conn)
}

pub fn create(path: &Path, name: &str) -> Result<(), String> {
    create_encrypted(path, name, None)
}

pub(crate) fn create_encrypted(path: &Path, name: &str, mark: Option<&Hash>) -> Result<(), String> {
    let name = validate_name(name)?;
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode = DELETE;").map_err(|e| e.to_string())?;
    conn.execute_batch(SCHEMA_SQL).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('version', ?1), ('created_at', ?2), ('name', ?3), ('next_id', '1')",
        params![SCHEMA_VERSION, now_secs().to_string(), name],
    )
    .map_err(|e| e.to_string())?;
    if let Some(mark) = mark {
        conn.execute("INSERT INTO meta VALUES ('encryption', ?1)", [hex::encode(mark)]).map_err(|e| e.to_string())?;
    }
    validate_schema(&conn)?;
    Ok(())
}

pub fn meta(path: &Path) -> Result<IndexMeta, String> {
    read_meta(&open_ro(path)?)
}

pub(crate) fn read_meta(conn: &Connection) -> Result<IndexMeta, String> {
    let mut stmt = conn.prepare("SELECT key, value FROM meta").map_err(|e| e.to_string())?;
    let mut meta = IndexMeta { name: String::new(), created_at: 0, encryption: None };
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (key, value) = row.map_err(|e| e.to_string())?;
        match key.as_str() {
            "name" => meta.name = value,
            "encryption" => meta.encryption = Some(value),
            "created_at" => meta.created_at = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    if meta.name.is_empty() {
        meta.name = "unnamed".into();
    }
    Ok(meta)
}

pub fn rename(path: &Path, name: &str) -> Result<(), String> {
    let name = validate_name(name)?;
    let conn = open_rw(path)?;
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('name', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![name],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Bound the journal before SQLite materializes the old roots.
pub(crate) fn retained_roots(conn: &Connection) -> Result<Vec<Hash>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT root FROM files WHERE root IN
         (SELECT root FROM publish_dirty WHERE root IS NOT NULL)",
        )
        .map_err(crate::protocol::err)?;
    let rows = stmt.query_map([], |row| row.get(0)).map_err(crate::protocol::err)?;
    rows.collect::<Result<_, _>>().map_err(crate::protocol::err)
}

pub fn add_files(path: &Path, files: &[NewFile]) -> Result<(), String> {
    add_from(path, files, None)
}
pub(crate) fn add_from(path: &Path, files: &[NewFile], source: Option<&crate::protocol::Config>) -> Result<(), String> {
    let mut conn = open_rw(path)?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut next: i64 = tx
        .query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key='next_id'", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let mut config = crate::protocol::config(&tx)?;
    let added_at = now_secs();
    for f in files {
        let row = FileEntry {
            id: next as u64,
            name: f.name.clone(),
            root: f.root.map(hex::encode),
            size: f.size,
            plain: f.plain.map(hex::encode),
            added_at,
            fields: match source {
                Some(src) => config.copy_fields(&tx, src, &f.fields)?,
                None => config.bind_fields(Some(&tx), &f.fields)?,
            },
            source: f.source.as_ref().map(Source::to_json),
            files: f.files.clone(),
            path: None,
        };
        config.validate_file(&row)?;
        insert(&tx, &row)?;
        next = next.checked_add(1).ok_or("File ID space exhausted")?;
    }
    tx.execute("UPDATE meta SET value=? WHERE key='next_id'", [next]).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

pub(crate) fn insert(conn: &Connection, row: &FileEntry) -> Result<(), String> {
    let root = row.root.as_deref().map(hex::decode).transpose().map_err(|e| e.to_string())?;
    let plain = row.plain.as_deref().map(hex::decode).transpose().map_err(|e| e.to_string())?;
    conn.prepare_cached(
        "INSERT INTO files(id,name,root,size,added_at,fields,source,folded_name,plain,files,words) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
    )
    .map_err(|e| e.to_string())?
    .execute(params![
        row.id as i64,
        row.name,
        root,
        row.size as i64,
        row.added_at as i64,
        serde_json::to_string(&row.fields).map_err(|e| e.to_string())?,
        row.source.as_ref().map(Value::to_string),
        row.name.to_lowercase(),
        plain,
        row.files.as_ref().map(serde_json::to_string).transpose().map_err(|e| e.to_string())?,
        row.files.as_ref().map(|f| &f.words)
    ])
    .map_err(|e| format!("{}: {e}", row.name))?;
    Ok(())
}

/// Entries that are other indexes. They have no size, which has an index.
pub(crate) fn listed(path: &Path) -> Result<Vec<FileEntry>, String> {
    let conn = open_ro(path)?;
    let sql = format!("{} WHERE size=0 AND json_extract(source,'$.kind')='index' ORDER BY id", crate::search::COLUMNS);
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], file_row).map_err(|e| e.to_string())?;
    let rows: Vec<_> = rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    Ok(rows.into_iter().filter(|f| f.index().is_some()).collect())
}

/// Whether an older client, which did not know what listed indexes are, read this one without their IDs.
pub(crate) fn lacks_index_ids(path: &Path) -> bool {
    let sql = "SELECT EXISTS(SELECT 1 FROM files WHERE size=0 AND json_extract(source,'$.kind')='index'
        AND json_extract(source,'$.index_id') IS NULL)";
    open_ro(path).is_ok_and(|c| c.query_row(sql, [], |r| r.get(0)).unwrap_or(false))
}

/// Point an entry at a newer version of its index.
pub(crate) fn update_listed(path: &Path, id: u64, to: &ListedIndex, source: &Source) -> Result<(), String> {
    open_rw(path)?
        .execute(
            "UPDATE files SET name=?,folded_name=?,source=? WHERE id=?",
            params![to.name, to.name.to_lowercase(), source.to_json().to_string(), id as i64],
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn folders(path: &Path, size: u64) -> Result<Vec<FileEntry>, String> {
    let conn = open_ro(path)?;
    let mut stmt = conn
        .prepare(&format!("{} WHERE size=? AND files IS NOT NULL ORDER BY id", crate::search::COLUMNS))
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([size as i64], file_row).map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

/// The entry with this torrent, by the hash of its information in hexadecimal.
pub(crate) fn with_torrent(path: &Path, infohash: &str) -> Result<Option<FileEntry>, String> {
    let conn = open_ro(path)?;
    let mut stmt = conn
        .prepare(&format!("{} WHERE instr(source, ?) ORDER BY id", crate::search::COLUMNS))
        .map_err(|e| e.to_string())?;
    let rows = stmt.query_map([infohash], file_row).map_err(|e| e.to_string())?;
    for row in rows {
        let row = row.map_err(|e| e.to_string())?;
        let source = row.source.as_ref().and_then(|source| Source::from_json(source).ok());
        if source.as_ref().and_then(Source::torrent).is_some_and(|t| hex::encode(&t.infohash) == infohash) {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// Visit torrent sources, including those attached to entries with other mirrors.
pub(crate) fn visit_torrents(path: &Path, only: Option<u64>, mut visit: impl FnMut(u64, &[u8])) -> Result<(), String> {
    use crate::protocol::err;
    let db = open_ro(path)?;
    let query = if only.is_some() {
        "SELECT id,source FROM files WHERE source IS NOT NULL AND id=?1"
    } else {
        "SELECT id,source FROM files WHERE source IS NOT NULL AND instr(source,'infohash')"
    };
    let mut statement = db.prepare(query).map_err(err)?;
    let ids = only.map(|id| id as i64);
    let mut rows = statement.query(rusqlite::params_from_iter(ids)).map_err(err)?;
    while let Some(row) = rows.next().map_err(err)? {
        let raw: String = row.get(1).map_err(err)?;
        let source = serde_json::from_str(&raw).ok().and_then(|value| Source::from_json(&value).ok());
        if let Some(torrent) = source.as_ref().and_then(Source::torrent) {
            visit(row.get::<_, i64>(0).map_err(err)? as u64, &torrent.infohash);
        }
    }
    Ok(())
}

/// Call this for each entry that has a source.
fn with_sources(
    conn: &Connection,
    mut each: impl FnMut(FileEntry, Source) -> Result<(), String>,
) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("{} WHERE source IS NOT NULL ORDER BY id", crate::search::COLUMNS))
        .map_err(crate::protocol::err)?;
    for row in stmt.query_map([], file_row).map_err(crate::protocol::err)? {
        let row = row.map_err(crate::protocol::err)?;
        if let Some(Ok(source)) = row.source.as_ref().map(Source::from_json) {
            each(row, source)?;
        }
    }
    Ok(())
}

/// Move trackers with a personal key out of an index, as all its readers would get them.
pub(crate) fn separate_trackers(path: &Path, files: &crate::files::FileStore) -> Result<(), String> {
    let mut conn = open_rw(path)?;
    let tx = conn.transaction().map_err(crate::protocol::err)?;
    let mut changed = vec![];
    with_sources(&tx, |row, mut source| {
        let Some(t) = source.torrent_mut().filter(|t| !t.trackers.is_empty()) else { return Ok(()) };
        let mut local = files.clone();
        let private = crate::torrent::fetch_layout(&mut local, files, t).is_ok_and(|(layout, _)| layout.private);
        let all = t.trackers.clone();
        let public = crate::torrent::ledger::separate(files.base(), &t.infohash, all, private)?;
        if public != t.trackers {
            t.trackers = public;
            changed.push((row.id, source.to_json().to_string()));
        }
        Ok(())
    })?;
    for (id, source) in changed {
        tx.execute("UPDATE files SET source=? WHERE id=?", params![source, id as i64]).map_err(crate::protocol::err)?;
    }
    tx.commit().map_err(crate::protocol::err)
}

/// Which of these files an index lists, by themselves or in a folder.
pub(crate) fn lists(
    path: &Path,
    files: &crate::files::FileStore,
    roots: &std::collections::HashSet<Hash>,
) -> Result<std::collections::HashSet<Hash>, String> {
    let conn = open_ro(path)?;
    let mut found = std::collections::HashSet::new();
    let mut stmt = conn.prepare("SELECT EXISTS(SELECT 1 FROM files WHERE root=?)").map_err(crate::protocol::err)?;
    for root in roots {
        if stmt.query_row([root], |r| r.get(0)).map_err(crate::protocol::err)? {
            found.insert(*root);
        }
    }
    let mut stmt =
        conn.prepare(&format!("{} WHERE files IS NOT NULL", crate::search::COLUMNS)).map_err(crate::protocol::err)?;
    for row in stmt.query_map([], file_row).map_err(crate::protocol::err)? {
        let row = row.map_err(crate::protocol::err)?;
        let members = crate::folder::open(files, &mut files.clone(), &crate::access::Reader::Plain, &row)?;
        let members = members.iter().filter_map(|f| Hash::try_from(f.root.as_ref()?.as_slice()).ok());
        found.extend(members.filter(|root| roots.contains(root)));
    }
    Ok(found)
}

/// Whether an entry with the same contents is in this index.
pub(crate) fn contains(path: &Path, new: &FileEntry) -> Result<bool, String> {
    let content = |f: &FileEntry| (f.root.clone(), f.files.as_ref().map(|l| l.root.clone()));
    let conn = open_ro(path)?;
    let mut stmt = conn.prepare(&format!("{} WHERE size=?", crate::search::COLUMNS)).map_err(|e| e.to_string())?;
    for old in stmt.query_map([new.size as i64], file_row).map_err(|e| e.to_string())? {
        let old = old.map_err(|e| e.to_string())?;
        let same = match content(new) {
            (None, None) => old.source == new.source,
            hashes => content(&old) == hashes,
        };
        if same {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Update a row only if it still matches the copy that was checked.
pub(crate) fn replace(path: &Path, old: &FileEntry, new: &FileEntry) -> Result<(), String> {
    let mut conn = open_rw(path)?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut config = crate::protocol::config(&tx)?;
    let mut new = new.clone();
    new.fields = config.bind_fields(Some(&tx), &new.fields)?;
    config.validate_file(&new)?;
    let current = tx
        .query_row(&format!("{} WHERE id=?", crate::search::COLUMNS), [old.id as i64], file_row)
        .map_err(|e| e.to_string())?;
    if current != *old {
        return Err("The index changed. Try again.".into());
    }
    let text = |v: Result<String, serde_json::Error>| v.map_err(|e| e.to_string());
    tx.execute(
        "UPDATE files SET root=?,fields=?,source=?,files=?,words=? WHERE id=?",
        params![
            new.root.as_deref().map(hex::decode).transpose().map_err(crate::protocol::err)?,
            text(serde_json::to_string(&new.fields))?,
            new.source.as_ref().map(Value::to_string),
            new.files.as_ref().map(serde_json::to_string).map(text).transpose()?,
            new.files.as_ref().map(|f| &f.words),
            new.id as i64
        ],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

#[cfg(test)]
pub fn add_file(path: &Path, name: &str, root: &Hash, size: u64) -> Result<(), String> {
    add_files(path, &[NewFile::native(name, *root, size, Map::new())])
}

pub fn remove_file(path: &Path, id: u64) -> Result<(), String> {
    let conn = open_rw(path)?;
    match conn.execute("DELETE FROM files WHERE id = ?1", params![id as i64]).map_err(|e| e.to_string())? {
        0 => Err("That file is not in the index.".into()),
        _ => Ok(()),
    }
}

pub fn stats(path: &Path) -> Result<IndexStats, String> {
    let conn = open_ro(path)?;
    conn.query_row("SELECT COUNT(*), COALESCE(MAX(added_at), 0) FROM files", [], |row| {
        Ok(IndexStats { file_count: row.get::<_, i64>(0)? as u64, last_added_at: row.get::<_, i64>(1)? as u64 })
    })
    .map_err(|e| e.to_string())
}

pub fn list_files(path: &Path, limit: usize) -> Result<Vec<FileEntry>, String> {
    let conn = open_ro(path)?;
    let mut stmt =
        conn.prepare(&format!("{} ORDER BY id LIMIT ?1", crate::search::COLUMNS)).map_err(|e| e.to_string())?;
    let rows = stmt.query_map(params![limit as i64], file_row).map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

pub(crate) fn file_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    let root: Option<Vec<u8>> = row.get(1)?;
    let fields: String = row.get(4)?;
    let source: Option<String> = row.get(5)?;
    let plain: Option<Vec<u8>> = row.get(7)?;
    let files: Option<String> = row.get(8)?;
    let mut files: Option<Folder> = files
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e)))?;
    if let Some(folder) = &mut files {
        folder.words = row.get(9)?;
    }
    Ok(FileEntry {
        id: row.get::<_, i64>(6)? as u64,
        name: row.get(0)?,
        root: root.map(hex::encode),
        size: row.get::<_, i64>(2)? as u64,
        plain: plain.map(hex::encode),
        added_at: row.get::<_, i64>(3)? as u64,
        fields: serde_json::from_str(&fields)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e)))?,
        source: source
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e)))?,
        files,
        path: None,
    })
}

#[cfg(test)]
pub fn all_files(path: &Path) -> Result<Vec<FileEntry>, String> {
    // SQLite treats a negative LIMIT as unbounded.
    list_files(path, usize::MAX)
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Manifest {
    pub kind: String,
    pub name: String,
    pub directory: ByteBuf,
    pub count: u64,
    pub seq: u64,
    /// Genesis omits its own hash.
    pub index_id: Option<ByteBuf>,
    pub prev: Option<ByteBuf>,
    /// All successors retain both commitments.
    pub peering: Option<ByteBuf>,
    pub encryption: Option<ByteBuf>,
    pub signer: ByteBuf,
    pub sig: ByteBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) authority: Option<crate::authority::Authority>,
}

#[derive(Clone, Serialize, Debug, PartialEq)]
pub struct ChainInfo {
    pub index_id: String,
    pub seq: u64,
    pub signer: String,
    pub name: String,
}

pub(crate) const MAX_CHAIN_LEN: u64 = 100_000;
pub const MAX_INDEX_FILES: u64 = 1_000_000_000_000;

fn signed_message(
    name: &str,
    list: &Hash,
    count: u64,
    seq: u64,
    index_id: Option<&Hash>,
    prev: Option<&Hash>,
    marks: Marks,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(SIGN_CONTEXT.len() + 4 + name.len() + 32 + 8 + 8 + 32 + 32 + 66);
    msg.extend_from_slice(SIGN_CONTEXT);
    msg.extend_from_slice(&(name.len() as u32).to_le_bytes());
    msg.extend_from_slice(name.as_bytes());
    msg.extend_from_slice(list);
    msg.extend_from_slice(&count.to_le_bytes());
    msg.extend_from_slice(&seq.to_le_bytes());
    msg.extend_from_slice(index_id.unwrap_or(&[0u8; 32]));
    msg.extend_from_slice(prev.unwrap_or(&[0u8; 32]));
    for mark in [marks.peering, marks.encryption] {
        msg.push(mark.is_some() as u8);
        msg.extend_from_slice(&mark.unwrap_or_default());
    }
    msg
}

fn to_hash(bytes: &[u8], what: &str) -> Result<Hash, String> {
    bytes.try_into().map_err(|_| format!("manifest {what} is not 32 bytes"))
}

impl Manifest {
    #[allow(clippy::too_many_arguments)]
    fn build(
        name: &str,
        list: &Hash,
        count: u64,
        seq: u64,
        index_id: Option<&Hash>,
        prev: Option<&Hash>,
        marks: Marks,
        key: &SigningKey,
    ) -> Self {
        let sig = key.sign(&signed_message(name, list, count, seq, index_id, prev, marks));
        Manifest {
            kind: MANIFEST_KIND.into(),
            name: name.to_string(),
            directory: ByteBuf::from(list.to_vec()),
            count,
            seq,
            index_id: index_id.map(|i| ByteBuf::from(i.to_vec())),
            prev: prev.map(|p| ByteBuf::from(p.to_vec())),
            peering: marks.peering.map(|m| ByteBuf::from(m.to_vec())),
            encryption: marks.encryption.map(|m| ByteBuf::from(m.to_vec())),
            signer: ByteBuf::from(key.verifying_key().to_bytes().to_vec()),
            sig: ByteBuf::from(sig.to_bytes().to_vec()),
            authority: None,
        }
    }

    #[cfg(test)]
    pub fn genesis(name: &str, list: &Hash, count: u64, key: &SigningKey) -> Self {
        Self::first(name, list, count, Marks::default(), key)
    }

    pub fn first(name: &str, list: &Hash, count: u64, marks: Marks, key: &SigningKey) -> Self {
        Self::build(name, list, count, 0, None, None, marks, key)
    }

    pub fn next(
        prev: &Manifest,
        prev_hash: &Hash,
        name: &str,
        list: &Hash,
        count: u64,
        key: &SigningKey,
    ) -> Result<Self, String> {
        if prev.authority.is_some() || prev.signer.as_slice() != key.verifying_key().as_bytes() {
            return Err(
                "this index was first published with a different key; later versions must use the same key".into()
            );
        }
        let index_id = prev.index_id_or(prev_hash)?;
        let seq = prev.seq.checked_add(1).ok_or("sequence overflow")?;
        Ok(Self::build(name, list, count, seq, Some(&index_id), Some(prev_hash), prev.marks()?, key))
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![MANIFEST];
        serde_ipld_dagcbor::to_writer(&mut out, self).expect("manifest is always encodable");
        out
    }

    pub fn decode(block: &[u8]) -> Result<Self, String> {
        match block.first() {
            Some(&MANIFEST) => crate::protocol::decode(&block[1..]).map_err(|e| format!("bad manifest encoding: {e}")),
            Some(other) => Err(format!("expected a manifest, got type {other}")),
            None => Err("empty manifest".into()),
        }
    }

    pub fn directory_hash(&self) -> Result<Hash, String> {
        to_hash(&self.directory, "directory")
    }

    pub fn index_id(&self) -> Result<Option<Hash>, String> {
        self.index_id.as_ref().map(|i| to_hash(i, "index_id")).transpose()
    }

    pub fn index_id_or(&self, own_hash: &Hash) -> Result<Hash, String> {
        Ok(self.index_id()?.unwrap_or(*own_hash))
    }

    pub fn prev_hash(&self) -> Result<Option<Hash>, String> {
        self.prev.as_ref().map(|p| to_hash(p, "prev")).transpose()
    }

    pub fn marks(&self) -> Result<Marks, String> {
        let mark = |m: &Option<ByteBuf>, what| m.as_ref().map(|m| to_hash(m, what)).transpose();
        Ok(Marks {
            peering: mark(&self.peering, "peering commitment")?,
            encryption: mark(&self.encryption, "encryption commitment")?,
        })
    }

    pub fn signer_key(&self) -> Result<VerifyingKey, String> {
        VerifyingKey::try_from(self.signer.as_slice()).map_err(|e| format!("bad signer key: {e}"))
    }

    pub fn signer_hex(&self) -> String {
        hex::encode(&self.signer)
    }

    /// Verify one version. Use verify_chain for ancestry.
    pub fn verify(&self) -> Result<(), String> {
        if self.kind != MANIFEST_KIND {
            return Err(format!("not an index manifest (kind {:?})", self.kind));
        }
        if validate_name(&self.name).map_or(true, |n| n != self.name) {
            return Err("manifest carries an invalid index name".into());
        }
        if self.count > MAX_INDEX_FILES {
            return Err(format!("index claims {} files, more than the supported {MAX_INDEX_FILES}", self.count));
        }
        let list = self.directory_hash()?;
        let index_id = self.index_id()?;
        let prev = self.prev_hash()?;
        if prev.is_none() {
            if self.seq != 0 {
                return Err(format!("genesis version must have sequence 0, has {}", self.seq));
            }
            if index_id.is_some() {
                return Err("genesis version must not carry an index_id".into());
            }
        } else {
            if self.seq == 0 {
                return Err("sequence 0 must be the genesis version".into());
            }
            if index_id.is_none() {
                return Err("non-genesis version must carry an index_id".into());
            }
        }
        if self.authority.is_some() {
            self.marks()?;
            return self.verify_approvals();
        }
        let key = self.signer_key()?;
        let sig = Signature::from_slice(&self.sig).map_err(|e| format!("bad signature encoding: {e}"))?;
        key.verify_strict(
            &signed_message(&self.name, &list, self.count, self.seq, index_id.as_ref(), prev.as_ref(), self.marks()?),
            &sig,
        )
        .map_err(|_| "signature does not match signer and content".to_string())
    }
}

pub fn verify_chain(
    head: &Manifest,
    head_hash: &Hash,
    fetch: &mut dyn FnMut(&Hash) -> Result<Vec<u8>, String>,
) -> Result<ChainInfo, String> {
    head.verify()?;
    if crate::files::hash_bytes(&head.encode()) != *head_hash {
        return Err("Incorrect version hash".into());
    }
    if head.seq > MAX_CHAIN_LEN {
        return Err(format!("sequence {} is beyond the supported chain length", head.seq));
    }
    let signer = head.signer.clone();
    let index_id = head.index_id_or(head_hash)?;
    let marks = head.marks()?;
    let mut current = head.clone();
    let mut current_hash = *head_hash;
    while let Some(prev_hash) = current.prev_hash()? {
        let block = fetch(&prev_hash).map_err(|e| format!("version {} of the chain: {e}", current.seq - 1))?;
        if crate::files::hash_bytes(&block) != prev_hash {
            return Err("Incorrect previous version hash".into());
        }
        let prev = Manifest::decode(&block)?;
        prev.verify().map_err(|e| format!("version {}: {e}", prev.seq))?;
        current.authorized_by(&prev)?;
        if prev.signer != signer {
            return Err(format!("version {} was signed by a different key", prev.seq));
        }
        if prev.marks()? != marks {
            return Err(format!("version {} has different peering or encryption keys", prev.seq));
        }
        if prev.index_id_or(&prev_hash)? != index_id {
            return Err(format!("version {} belongs to a different index", prev.seq));
        }
        if prev.seq.checked_add(1) != Some(current.seq) {
            return Err(format!(
                "sequence jumps from {} to {}; versions must increase by exactly one",
                prev.seq, current.seq
            ));
        }
        current = prev;
        current_hash = prev_hash;
    }
    if current_hash != index_id {
        return Err("chain's genesis hash does not match the claimed index id".into());
    }
    Ok(ChainInfo {
        index_id: hex::encode(index_id),
        seq: head.seq,
        signer: hex::encode(&signer),
        name: head.name.clone(),
    })
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Published {
    pub id: String,
    pub directory: String,
    pub count: u64,
    pub signer: String,
    pub key_name: String,
    pub published_at: u64,
    #[serde(default)]
    pub index_id: String,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub prev: Option<String>,
}

impl Published {
    pub fn is_current(&self) -> bool {
        !self.index_id.is_empty() && !self.directory.is_empty()
    }
}

pub const INDEXES_DIR: &str = "indexes";

pub fn indexes_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(INDEXES_DIR)
}

pub fn local_index_file(data_dir: &Path, id: &str) -> PathBuf {
    indexes_dir(data_dir).join(format!("{id}.sqlite"))
}

pub fn local_index(data_dir: &Path, id: &str) -> Option<PathBuf> {
    if !is_local_index_id(id) {
        return None;
    }
    Some(local_index_file(data_dir, id)).filter(|p| p.is_file())
}

pub fn local_indexes(data_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(indexes_dir(data_dir)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()?.to_str()? != "sqlite" {
                return None;
            }
            let id = path.file_stem()?.to_str()?.to_string();
            if !is_local_index_id(&id) {
                return None;
            }
            Some((id, path))
        })
        .collect()
}

pub fn published_file(data_dir: &Path, id: &str) -> PathBuf {
    indexes_dir(data_dir).join(format!("{id}.published.json"))
}

pub fn is_local_index_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn load_published(data_dir: &Path, id: &str) -> Option<Published> {
    fs::read(published_file(data_dir, id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Published>(&bytes).ok())
        .filter(Published::is_current)
}

pub fn fetched_file(data_dir: &Path, version_hex: &str) -> PathBuf {
    data_dir.join(FETCHED_DIR).join(format!("{version_hex}.sqlite"))
}

pub const FETCHED_DIR: &str = "fetched";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct KnownIndex {
    #[serde(default)]
    pub light: bool,
    pub index_id: String,
    pub signer: String,
    pub seq: u64,
    pub version: String,
    pub name: String,
    pub updated_at: u64,
}

const KNOWN_FILE: &str = "known_indexes.json";

pub(crate) fn known_path(data_dir: &Path) -> PathBuf {
    data_dir.join(KNOWN_FILE)
}

pub fn known_indexes(data_dir: &Path) -> Result<Vec<KnownIndex>, String> {
    match fs::read(known_path(data_dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("known indexes file is corrupt: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn known_index(data_dir: &Path, index_id: &str) -> Result<Option<KnownIndex>, String> {
    Ok(known_indexes(data_dir)?.into_iter().find(|k| k.index_id == index_id))
}

pub fn forget_index(data_dir: &Path, index_id: &str) -> Result<(), String> {
    let _lock = crate::write_lock(data_dir)?;
    let mut known = known_indexes(data_dir)?;
    let old_len = known.len();
    known.retain(|k| k.index_id != index_id);
    if known.len() == old_len {
        return Err("Index is not followed.".into());
    }
    write_known(data_dir, &known)
}

fn write_known(data_dir: &Path, known: &[KnownIndex]) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let path = known_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(known).expect("serializable")).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

pub fn remember_index(data_dir: &Path, info: &ChainInfo, version: &str, name: &str) -> Result<(), String> {
    record_head(data_dir, info, version, name, Some(false))
}

/// Recheck the subscription under lock to avoid undoing an unfollow.
pub fn advance_followed(data_dir: &Path, info: &ChainInfo, version: &str) -> Result<(), String> {
    record_head(data_dir, info, version, &info.name, None)
}

pub fn remember_light(dir: &Path, info: &ChainInfo, version: &str) -> Result<(), String> {
    record_head(dir, info, version, &info.name, Some(true))
}

fn record_head(data_dir: &Path, info: &ChainInfo, version: &str, name: &str, mode: Option<bool>) -> Result<(), String> {
    let _lock = crate::write_lock(data_dir)?;
    let mut known = known_indexes(data_dir)?;
    match known.iter_mut().find(|k| k.index_id == info.index_id) {
        Some(existing) if existing.signer != info.signer => {
            return Err(format!(
                "invalid: this index was previously signed by {}, now by {}",
                existing.signer, info.signer
            ));
        }
        Some(_) if mode.is_none() && !crate::replication::follows(data_dir, &info.index_id) => {
            return Err("Updates paused".into())
        }
        Some(existing) if mode.is_none() && info.seq <= existing.seq => return Err("Already up to date.".into()),
        None if mode.is_none() => return Err("Index is no longer followed.".into()),
        Some(existing) if info.seq == existing.seq && existing.version != version => {
            return Err("Conflicting version at the same sequence".into())
        }
        Some(existing) => {
            if info.seq >= existing.seq {
                if let Some(light) = mode {
                    existing.light = light
                }
                existing.seq = info.seq;
                existing.version = version.to_string();
                existing.name = name.to_string();
                existing.updated_at = now_secs();
            }
        }
        None => known.push(KnownIndex {
            light: mode.unwrap_or(false),
            index_id: info.index_id.clone(),
            signer: info.signer.clone(),
            seq: info.seq,
            version: version.to_string(),
            name: name.to_string(),
            updated_at: now_secs(),
        }),
    }
    write_known(data_dir, &known)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct TrustedSigner {
    pub public_key: String,
    pub added_at: u64,
}

fn trusted_path(data_dir: &Path) -> PathBuf {
    data_dir.join(TRUSTED_FILE)
}

pub fn trusted_signers(data_dir: &Path) -> Result<Vec<TrustedSigner>, String> {
    match fs::read(trusted_path(data_dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("trusted signers file is corrupt: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn is_trusted(data_dir: &Path, public_key_hex: &str) -> Result<bool, String> {
    Ok(trusted_signers(data_dir)?.iter().any(|s| s.public_key == public_key_hex))
}

pub fn trust_signer(data_dir: &Path, public_key_hex: &str) -> Result<(), String> {
    let _lock = crate::write_lock(data_dir)?;
    let mut signers = trusted_signers(data_dir)?;
    if signers.iter().any(|s| s.public_key == public_key_hex) {
        return Ok(());
    }
    signers.push(TrustedSigner { public_key: public_key_hex.to_string(), added_at: now_secs() });
    fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let path = trusted_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&signers).expect("serializable")).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::hash_bytes as hash_block;
    use rand::rngs::OsRng;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nova-index-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn field(k: &str, v: serde_json::Value) -> (String, serde_json::Value) {
        (k.to_string(), v)
    }

    #[test]
    fn index_stores_files_and_meta() {
        let dir = temp_dir("files");
        let path = dir.join("one.sqlite");
        create(&path, "  Photos ").unwrap();
        let m = meta(&path).unwrap();
        assert_eq!(m.name, "Photos");
        assert!(m.created_at > 0);
        assert!(list_files(&path, 10).unwrap().is_empty());
        assert_eq!(stats(&path).unwrap().file_count, 0);

        add_file(&path, "a.txt", &[1u8; 32], 10).unwrap();
        let fields: Map<String, Value> =
            [field("camera", "X100".into()), field("tags", serde_json::json!(["beach", "2024"]))].into_iter().collect();
        add_files(&path, &[NewFile::native("b.bin", [2u8; 32], 20, fields.clone())]).unwrap();
        let torrent = Source::Torrent(crate::entry::TorrentSource {
            file: Some(0),
            infohash: ByteBuf::from(vec![5u8; 20]),
            trackers: vec![],
            info_root: ByteBuf::from(vec![6u8; 32]),
            info_size: 9,
        });
        add_files(
            &path,
            &[NewFile {
                root: None,
                source: Some(torrent.clone()),
                ..NewFile::native("c.iso", [0; 32], 30, Map::new())
            }],
        )
        .unwrap();
        let files = list_files(&path, 10).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].name, "a.txt");
        assert_eq!(files[0].root.as_deref(), Some(hex::encode([1u8; 32]).as_str()));
        assert!(files[0].fields.is_empty());
        assert!(files[0].source.is_none());
        assert_eq!(files[1].size, 20);
        assert_eq!(files[1].fields, fields);
        assert_eq!(files[2].root, None);
        assert_eq!(files[2].source.as_ref().map(Source::from_json), Some(Ok(torrent)));
        let none = NewFile { root: None, ..NewFile::native("x", [0; 32], 1, Map::new()) };
        assert!(add_files(&path, &[none]).is_err());
        assert_eq!(list_files(&path, 1).unwrap().len(), 1);
        let st = stats(&path).unwrap();
        assert_eq!(st.file_count, 3);
        assert!(st.last_added_at > 0);

        rename(&path, "Holiday photos").unwrap();
        assert_eq!(meta(&path).unwrap().name, "Holiday photos");
        assert!(rename(&path, "   ").is_err());

        assert!(create(&path, "Other").is_err());
        assert_eq!(list_files(&path, 10).unwrap().len(), 3);
        assert!(create(&dir.join("two.sqlite"), "").is_err());
    }

    #[test]
    fn fields_are_indexed_by_the_schema() {
        let dir = temp_dir("fields");
        let path = dir.join("f.sqlite");
        create(&path, "ISOs").unwrap();
        let fields: Map<String, Value> = [
            field("distro", "Ubuntu".into()),
            field("version", "24.04".into()),
            field("lts", true.into()),
            field("size_gb", 5.into()),
            field("tags", serde_json::json!(["live", "desktop"])),
            field("nothing", Value::Null),
        ]
        .into_iter()
        .collect();
        add_files(&path, &[NewFile::native("ubuntu-24.04-desktop-amd64.iso", [9u8; 32], 1, fields)]).unwrap();
        add_file(&path, "debian-12.iso", &[8u8; 32], 1).unwrap();

        let conn = open_rw(&path).unwrap();
        let count = |sql: &str, arg: &str| -> i64 { conn.query_row(sql, [arg], |r| r.get(0)).unwrap() };
        let fts = "SELECT COUNT(*) FROM files_fts WHERE files_fts MATCH ?1";
        assert_eq!(count(fts, "ubuntu"), 1);
        assert_eq!(count(fts, "\"24.04\"*"), 1);
        assert_eq!(count(fts, "desk*"), 1);
        assert_eq!(count(fts, "debian"), 1);
        assert_eq!(count(fts, "fedora"), 0);

        let kv = "SELECT COUNT(*) FROM file_fields WHERE key || '=' || value = ?1";
        assert_eq!(count(kv, "distro=Ubuntu"), 1);
        assert_eq!(count(kv, "lts=true"), 1);
        assert_eq!(count(kv, "size_gb=5"), 1);
        assert_eq!(count(kv, "tags=live"), 1);
        assert_eq!(count(kv, "tags=desktop"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM file_fields WHERE key = ?1", "nothing"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM file_fields WHERE key = 'distro' AND value LIKE ?1", "ubu%"), 1);
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT file_id FROM file_fields WHERE key = 'distro' AND value LIKE 'ubu%'",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plan.contains("file_fields_by_key"), "{plan}");

        conn.execute("UPDATE files SET fields = json_set(fields, '$.distro', 'Kubuntu') WHERE name LIKE 'ubuntu%'", [])
            .unwrap();
        assert_eq!(count(kv, "distro=Kubuntu"), 1);
        assert_eq!(count(kv, "distro=Ubuntu"), 0);
        assert_eq!(count(fts, "kubuntu"), 1);
        conn.execute("DELETE FROM files WHERE name LIKE 'ubuntu%'", []).unwrap();
        assert_eq!(count(fts, "kubuntu"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM file_fields WHERE key = ?1", "distro"), 0);

        assert!(conn
            .execute("INSERT INTO files (name, root, size, added_at, fields) VALUES ('x', x'00', 1, 1, '[1]')", [])
            .is_err());
    }

    #[test]
    fn anything_but_the_schema_is_malformed() {
        let dir = temp_dir("malformed");
        let good = dir.join("good.sqlite");
        create(&good, "ok").unwrap();
        assert!(meta(&good).is_ok());

        let tamper = |name: &str, sql: &str| {
            let path = dir.join(format!("{name}.sqlite"));
            fs::copy(&good, &path).unwrap();
            Connection::open(&path).unwrap().execute_batch(sql).unwrap();
            let err = meta(&path).unwrap_err();
            assert!(err.starts_with("malformed index"), "{name}: {err}");
            assert!(list_files(&path, 1).is_err());
            assert!(stats(&path).is_err());
            assert!(add_file(&path, "a", &[0u8; 32], 1).is_err());
        };
        tamper("extra-table", "CREATE TABLE notes (x)");
        tamper("no-fts", "DROP TABLE files_fts");
        tamper("no-key-index", "DROP INDEX file_fields_by_key");
        tamper("no-trigger", "DROP TRIGGER files_ai");
        tamper(
            "changed-trigger",
            "DROP TRIGGER files_bd; CREATE TRIGGER files_bd BEFORE DELETE ON files BEGIN SELECT 1; END",
        );
        tamper("no-version", "DELETE FROM meta WHERE key = 'version'");
        tamper("extra-column", "ALTER TABLE files ADD COLUMN extra TEXT");

        let analyzed = dir.join("analyzed.sqlite");
        fs::copy(&good, &analyzed).unwrap();
        Connection::open(&analyzed).unwrap().execute_batch("ANALYZE").unwrap();
        assert!(meta(&analyzed).is_ok());

        fs::write(dir.join("junk.sqlite"), b"hello").unwrap();
        assert!(meta(&dir.join("junk.sqlite")).is_err());
    }

    #[test]
    fn manifest_round_trips_and_verifies() {
        let key = SigningKey::generate(&mut OsRng);
        let root = [7u8; 32];
        let manifest = Manifest::genesis("Photos", &root, 1234, &key);
        assert!(manifest.verify().is_ok());
        assert_eq!(manifest.seq, 0);
        assert!(manifest.index_id.is_none());
        assert!(manifest.prev.is_none());

        let block = manifest.encode();
        assert_eq!(block[0], MANIFEST);
        let decoded = Manifest::decode(&block).unwrap();
        assert_eq!(decoded, manifest);
        assert!(decoded.verify().is_ok());

        assert_eq!(hash_block(&Manifest::genesis("Photos", &root, 1234, &key).encode()), hash_block(&block));
    }

    #[test]
    fn tampered_manifest_fails_verification() {
        let key = SigningKey::generate(&mut OsRng);
        let good = Manifest::genesis("Photos", &[7u8; 32], 1234, &key);

        let mut m = good.clone();
        m.directory = ByteBuf::from(vec![8u8; 32]);
        assert!(m.verify().is_err());

        let other = SigningKey::generate(&mut OsRng);
        let mut m = good.clone();
        m.signer = ByteBuf::from(other.verifying_key().to_bytes().to_vec());
        assert!(m.verify().is_err());

        let mut m = good.clone();
        m.kind = "other".into();
        assert!(m.verify().is_err());

        let mut m = good.clone();
        m.name = "Renamed".into();
        assert!(m.verify().is_err());
        let mut m = good.clone();
        m.count += 1;
        assert!(m.verify().is_err());
        let long = "x".repeat(MAX_INDEX_NAME_LEN + 1);
        assert!(Manifest::genesis(&long, &[7u8; 32], 1, &key).verify().is_err());
        assert!(Manifest::genesis(" padded ", &[7u8; 32], 1, &key).verify().is_err());
        assert!(Manifest::genesis("ok", &[7u8; 32], MAX_INDEX_FILES + 1, &key).verify().is_err());
        for name in ["a\u{1b}[2J", "a\nb", "safe\u{202e}gpj", "a\u{9b}m"] {
            assert!(Manifest::genesis(name, &[7u8; 32], 1, &key).verify().is_err());
        }

        let mut m = good.clone();
        m.seq = 1;
        assert!(m.verify().is_err());
        let mut m = good.clone();
        m.index_id = Some(ByteBuf::from(vec![9u8; 32]));
        assert!(m.verify().is_err());
    }

    fn chain_fetcher(blocks: &[Vec<u8>]) -> impl FnMut(&Hash) -> Result<Vec<u8>, String> + '_ {
        move |hash| blocks.iter().find(|b| hash_block(b) == *hash).cloned().ok_or_else(|| "not found".to_string())
    }

    #[test]
    fn version_chain_verifies_back_to_genesis() {
        let key = SigningKey::generate(&mut OsRng);
        let v0 = Manifest::genesis("Photos", &[1u8; 32], 10, &key);
        let h0 = hash_block(&v0.encode());
        let v1 = Manifest::next(&v0, &h0, "Photos", &[2u8; 32], 20, &key).unwrap();
        let h1 = hash_block(&v1.encode());
        let v2 = Manifest::next(&v1, &h1, "Photos", &[3u8; 32], 30, &key).unwrap();
        let h2 = hash_block(&v2.encode());
        assert_eq!(v2.seq, 2);
        assert_eq!(v1.index_id.as_ref().unwrap().as_slice(), &h0, "index id is the genesis hash");
        assert_eq!(v2.index_id, v1.index_id);
        assert_eq!(v2.prev.as_ref().unwrap().as_slice(), &h1);

        let blocks = vec![v0.encode(), v1.encode(), v2.encode()];
        let info = verify_chain(&v2, &h2, &mut chain_fetcher(&blocks)).unwrap();
        assert_eq!(info.seq, 2);
        assert_eq!(info.index_id, hex::encode(h0));
        assert_eq!(info.signer, hex::encode(key.verifying_key().to_bytes()));

        let info = verify_chain(&v0, &h0, &mut |_| Err("should not fetch".into())).unwrap();
        assert_eq!(info.seq, 0);
        assert_eq!(info.index_id, hex::encode(h0));

        let partial = vec![v2.encode()];
        assert!(verify_chain(&v2, &h2, &mut chain_fetcher(&partial)).is_err());
    }

    #[test]
    fn chain_rejects_sequence_gaps_and_other_signers() {
        let key = SigningKey::generate(&mut OsRng);
        let other = SigningKey::generate(&mut OsRng);
        let v0 = Manifest::genesis("Photos", &[1u8; 32], 10, &key);
        let h0 = hash_block(&v0.encode());
        let hashed = |m: &Manifest| hash_block(&m.encode());

        assert!(Manifest::next(&v0, &h0, "Photos", &[2u8; 32], 20, &other).is_err());

        let skipped = Manifest::build("Photos", &[2u8; 32], 20, 2, Some(&h0), Some(&h0), Marks::default(), &key);
        assert!(skipped.verify().is_ok(), "signature itself is fine");
        let blocks = vec![v0.encode(), skipped.encode()];
        let err = verify_chain(&skipped, &hashed(&skipped), &mut chain_fetcher(&blocks)).unwrap_err();
        assert!(err.contains("exactly one"), "{err}");

        let foreign0 = Manifest::genesis("Photos", &[1u8; 32], 10, &other);
        let fh0 = hash_block(&foreign0.encode());
        let hijack = Manifest::build("Photos", &[2u8; 32], 20, 1, Some(&fh0), Some(&fh0), Marks::default(), &key);
        let blocks = vec![foreign0.encode(), hijack.encode()];
        let err = verify_chain(&hijack, &hashed(&hijack), &mut chain_fetcher(&blocks)).unwrap_err();
        assert!(err.contains("different key"), "{err}");

        let wrong_id =
            Manifest::build("Photos", &[2u8; 32], 20, 1, Some(&[5u8; 32]), Some(&h0), Marks::default(), &key);
        let blocks = vec![v0.encode(), wrong_id.encode()];
        let err = verify_chain(&wrong_id, &hashed(&wrong_id), &mut chain_fetcher(&blocks)).unwrap_err();
        assert!(err.contains("different index"), "{err}");

        assert_ne!(h0, fh0);

        let zero = Manifest::build("Photos", &[2u8; 32], 20, 0, Some(&h0), Some(&h0), Marks::default(), &key);
        assert!(zero.verify().is_err());
        let no_id = Manifest::build("Photos", &[2u8; 32], 20, 1, None, Some(&h0), Marks::default(), &key);
        assert!(no_id.verify().is_err());
    }

    #[test]
    fn known_indexes_bind_index_id_to_signer() {
        let dir = temp_dir("known");
        let a = ChainInfo { index_id: "idx".into(), seq: 0, signer: "s1".into(), name: "Photos".into() };
        remember_index(&dir, &a, "v0", "Photos").unwrap();

        let a2 = ChainInfo { index_id: "idx".into(), seq: 3, signer: "s1".into(), name: "Photos".into() };
        remember_index(&dir, &a2, "v3", "Photos renamed").unwrap();
        let known = known_indexes(&dir).unwrap();
        assert_eq!(known.len(), 1);
        assert_eq!(known[0].seq, 3);
        assert_eq!(known[0].version, "v3");

        remember_index(&dir, &a, "v0", "Photos").unwrap();
        assert_eq!(known_indexes(&dir).unwrap()[0].seq, 3);

        let b = ChainInfo { index_id: "idx".into(), seq: 4, signer: "s2".into(), name: "Photos".into() };
        let err = remember_index(&dir, &b, "v4", "Evil").unwrap_err();
        assert!(err.contains("invalid"), "{err}");
        assert_eq!(known_indexes(&dir).unwrap()[0].signer, "s1");

        assert!(known_index(&dir, "idx").unwrap().is_some());
        forget_index(&dir, "idx").unwrap();
        assert!(advance_followed(&dir, &a2, "v3").is_err(), "an in-flight pull must not restore an unfollowed index");
        assert!(known_index(&dir, "idx").unwrap().is_none());
    }

    #[test]
    fn trusted_signers_persist() {
        let dir = temp_dir("trust");
        assert!(!is_trusted(&dir, "abc").unwrap());
        trust_signer(&dir, "abc").unwrap();
        trust_signer(&dir, "abc").unwrap();
        assert!(is_trusted(&dir, "abc").unwrap());
        assert_eq!(trusted_signers(&dir).unwrap().len(), 1);
    }
}
