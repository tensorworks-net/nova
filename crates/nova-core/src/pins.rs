use crate::{
    files::{Hash, RANGE_BYTES},
    protocol::{err, Block, MAX_BLOCK},
};
use rusqlite::{params, Connection, OpenFlags};
use std::{fs, path::Path};

const MAP: &str = "pinned-blocks.sqlite";
/// Marks torrent padding, which is zeros and has no stored file.
pub(crate) const ZEROS: Hash = [0; 32];
pub(crate) struct Part {
    pub root: Hash,
    pub block: Block,
    pub offset: u64,
    pub start: u64,
    pub len: u64,
}
pub(crate) fn open(base: &Path) -> Result<Connection, String> {
    crate::database::open(&base.join(MAP))
}

pub(crate) fn record(base: &Path, parts: impl Iterator<Item = Part>) -> Result<(), String> {
    let mut db = open(base)?;
    let tx = db.transaction().map_err(err)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS parts(
        address BLOB, pos INTEGER, root BLOB, start INTEGER, len INTEGER, size INTEGER,
        PRIMARY KEY(address,pos)) WITHOUT ROWID",
    )
    .map_err(err)?;
    {
        let mut insert = tx
            .prepare(
                "INSERT INTO parts VALUES (?,?,?,?,?,?)
            ON CONFLICT(address,pos) DO UPDATE SET root=excluded.root,start=excluded.start,len=excluded.len
            WHERE excluded.len>parts.len",
            )
            .map_err(err)?;
        let mut blocks = vec![];
        for part in parts {
            let address = part.block.address()?;
            blocks.push((address, part.block.size));
            insert
                .execute(params![
                    address,
                    part.offset as i64,
                    part.root,
                    part.start as i64,
                    part.len as i64,
                    part.block.size as i64
                ])
                .map_err(err)?;
        }
        crate::seeding::remember(base, blocks)?;
    }
    tx.commit().map_err(err)
}

struct Location {
    root: Hash,
    pos: u64,
    start: u64,
    end: u64,
}
pub(crate) struct Pin(Vec<Location>);
pub(crate) fn lookup(base: &Path, address: &Hash) -> Option<Pin> {
    let file = base.join(MAP);
    if !file.is_file() {
        return None;
    }
    let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let mut stmt =
        db.prepare("SELECT root,pos,start,len,size FROM parts WHERE address=? ORDER BY pos LIMIT 256").ok()?;
    let mut rows = stmt.query([address]).ok()?;
    let mut parts = vec![];
    let mut cursor = 0;
    while let Some(r) = rows.next().ok()? {
        let root: Hash = r.get(0).ok()?;
        let pos: u64 = r.get::<_, i64>(1).ok()?.try_into().ok()?;
        let start: u64 = r.get::<_, i64>(2).ok()?.try_into().ok()?;
        let len: u64 = r.get::<_, i64>(3).ok()?.try_into().ok()?;
        let size: u64 = r.get::<_, i64>(4).ok()?.try_into().ok()?;
        let end = pos.checked_add(len)?;
        if pos > cursor || end > size || size > MAX_BLOCK {
            return None;
        }
        if end <= cursor {
            continue;
        }
        let path = crate::files::resolve(base.join("files").join(hex::encode(root)));
        if root != ZEROS && fs::metadata(path).ok()?.len() < start.checked_add(len)? {
            return None;
        }
        parts.push(Location { root, pos: cursor, start: start.checked_add(cursor - pos)?, end });
        cursor = end;
        if end == size {
            return Some(Pin(parts));
        }
    }
    None
}
impl Pin {
    pub fn size(&self) -> u64 {
        self.0.last().map_or(0, |part| part.end)
    }
    pub fn fragment(&self, base: &Path, offset: u64) -> Option<Vec<u8>> {
        let end = self.0.last()?.end.min(offset.checked_add(RANGE_BYTES)?);
        if offset >= end {
            return None;
        }
        let mut bytes = vec![0; (end - offset) as usize];
        for slice in &self.0 {
            let from = offset.max(slice.pos);
            let to = end.min(slice.end);
            if from >= to || slice.root == ZEROS {
                continue;
            }
            crate::files::read_slice(
                base,
                &slice.root,
                slice.start.checked_add(from - slice.pos)?,
                &mut bytes[(from - offset) as usize..(to - offset) as usize],
            )
            .ok()?;
        }
        Some(bytes)
    }
    pub fn verified(&self, base: &Path, block: &Block) -> bool {
        let mut bytes = Vec::new();
        for pos in (0..block.size).step_by(RANGE_BYTES as usize) {
            let Some(data) = self.fragment(base, pos) else { return false };
            bytes.extend(data);
        }
        block.verifies(&bytes)
    }
}
