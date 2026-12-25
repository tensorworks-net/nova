//! Small databases of a profile that downloads write to for each file.
use crate::protocol::err;
use rusqlite::Connection;
use std::path::Path;

/// Commits stay in order but are not flushed to the disk one by one, as that takes longer than getting a small file.
/// A power failure can lose the last of them. Something that commits often should keep a connection open, as closing
/// the last one flushes everything.
pub(crate) fn open(path: &Path) -> Result<Connection, String> {
    let db = Connection::open(path).map_err(err)?;
    db.busy_timeout(std::time::Duration::from_secs(10)).map_err(err)?;
    // Drives that cannot do this keep the old way.
    let _ = db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()));
    // It counts as open once it was read.
    db.execute_batch("PRAGMA synchronous=NORMAL; SELECT count(*) FROM sqlite_master").map_err(err)?;
    Ok(db)
}
