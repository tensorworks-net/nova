//! The whole result of a search in order, without holding its entries, so that any part can be read at once.
use crate::{
    distributed::{self, Mode},
    index, parse_hash,
    protocol::{self, err},
    query::{Query, Rank, Scalar, SearchEngine},
    search::{Database, COLUMNS},
    FileEntry, Hit, Nova,
};
use rusqlite::{Connection, Rows, Statement};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::ops::Range;

/// Entries of lightweight and peer searches, which have no database to read them from again.
const HELD: usize = crate::MAX_SEARCH_OFFSET;
/// Matches whose sort keys are kept while searching. Beyond this only their IDs are.
const KEYED: usize = 500_000;

/// An entry's ID, in two halves to save room, and its index.
#[derive(Clone, Copy)]
struct Place(u32, u32, u32);

impl Place {
    fn new(part: usize, id: u64) -> Self {
        Self((id >> 32) as u32, id as u32, part as u32)
    }

    fn id(self) -> u64 {
        u64::from(self.0) << 32 | u64::from(self.1)
    }
}

struct Part {
    db: Database,
    held: Option<BTreeMap<u64, FileEntry>>,
}

pub struct Listing {
    parts: Vec<Part>,
    order: Vec<Place>,
    capped: bool,
    /// What could not be searched, and how far lightweight and peer searches got.
    pub warnings: Vec<String>,
    pub coverage: Vec<distributed::Coverage>,
}

/// The matches of one index in order.
enum Stream<'a> {
    /// Read from an index of the database, limited to these sorted IDs.
    Walk(Rows<'a>, Option<Vec<u64>>, &'a Query),
    Keys(std::vec::IntoIter<(Rank, u64)>),
}

impl Stream<'_> {
    fn next(&mut self) -> Result<Option<(Rank, u64)>, String> {
        let (rows, only, q) = match self {
            Stream::Keys(keys) => return Ok(keys.next()),
            Stream::Walk(rows, only, q) => (rows, only, q),
        };
        while let Some(row) = rows.next().map_err(err)? {
            let id = row.get::<_, i64>(1).map_err(err)? as u64;
            if only.as_ref().is_some_and(|ids| ids.binary_search(&id).is_err()) {
                continue;
            }
            let key = match row.get(0).map_err(err)? {
                rusqlite::types::Value::Text(name) => Some(Scalar::Text(name)),
                rusqlite::types::Value::Integer(n) => Some(Scalar::Uint(n as u64)),
                _ => None,
            };
            return Ok(Some((q.key(key), id)));
        }
        Ok(None)
    }
}

enum Found {
    Walk(Option<Vec<u64>>),
    Keys(Vec<(Rank, u64)>),
}

/// The indexed column for a sort order.
fn column(q: &Query) -> Option<&'static str> {
    match q.sort.as_str() {
        "name" => Some("folded_name"),
        "size" => Some("size"),
        "id" => Some("id"),
        _ => None,
    }
}

fn matches(
    conn: &Connection,
    q: &Query,
    schema: &crate::query::Schema,
    stop: &dyn Fn() -> bool,
) -> Result<Found, String> {
    q.validate()?;
    let column = column(q);
    if q.words.is_empty() && q.filters.is_empty() && column.is_some() {
        return Ok(Found::Walk(None));
    }
    let (mut keys, mut ids, mut seen) = (vec![], vec![], 0usize);
    conn.scan(q, usize::MAX, &mut |file| {
        seen += 1;
        if seen.is_multiple_of(1024) && stop() {
            conn.get_interrupt_handle().interrupt();
        }
        if q.matches(&file, schema) {
            keys.push((q.rank(&file, schema), file.id));
            if column.is_some() && keys.len() == KEYED {
                ids.extend(keys.drain(..).map(|(_, id)| id));
            }
        }
    })?;
    if ids.is_empty() {
        keys.sort_unstable();
        return Ok(Found::Keys(keys));
    }
    ids.extend(keys.into_iter().map(|(_, id)| id));
    ids.sort_unstable();
    Ok(Found::Walk(Some(ids)))
}

/// Merge the matches of all indexes. None if it was stopped.
fn merge(mut streams: Vec<Stream>, stop: &dyn Fn() -> bool) -> Result<Option<Vec<Place>>, String> {
    let mut order: Vec<Place> = vec![];
    let halt = |order: &Vec<Place>| order.len().is_multiple_of(4096) && stop();
    if let [stream] = &mut streams[..] {
        while let Some((_, id)) = stream.next()? {
            if halt(&order) {
                return Ok(None);
            }
            order.push(Place::new(0, id));
        }
    } else {
        let mut heap = BinaryHeap::new();
        for (i, stream) in streams.iter_mut().enumerate() {
            heap.extend(stream.next()?.map(|(key, id)| Reverse((key, i, id))));
        }
        while let Some(Reverse((_, i, id))) = heap.pop() {
            if halt(&order) {
                return Ok(None);
            }
            order.push(Place::new(i, id));
            heap.extend(streams[i].next()?.map(|(key, id)| Reverse((key, i, id))));
        }
    }
    order.shrink_to_fit();
    Ok(Some(order))
}

/// Whether the first matches come without going through every entry.
pub fn starts_at_once(query: &str) -> bool {
    Query::parse(query, &Default::default())
        .is_ok_and(|q| q.words.is_empty() && q.filters.is_empty() && column(&q).is_some())
}

impl Nova {
    /// Put all matches in the order of [`Nova::search`]. Returns None once `stop` says so.
    pub fn listing(
        &self,
        scope: Option<&str>,
        query: &str,
        mode: Mode,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Listing>, String> {
        let (mut capped, mut warnings, mut coverage) = (false, vec![], vec![]);
        let mut found = vec![];
        for mut db in self.databases(scope)? {
            let result = (|| {
                if db.evaluates(mode) {
                    let version = db.version.as_ref().unwrap();
                    let (directory, config) = protocol::catalog(&db.node.files, version)?;
                    let mode = if mode == Mode::Distributed && config.reader.encrypted() { Mode::Verify } else { mode };
                    let q = config.parse_query(query)?;
                    let plan = distributed::Plan {
                        files: &db.node.files,
                        peers: if mode == Mode::Local { vec![] } else { self.addresses() },
                        mode,
                        version: parse_hash(version).ok_or("Bad version")?,
                        query: &q,
                        config: &config,
                        k: HELD,
                    };
                    let mut best = BTreeMap::new();
                    let status = plan.run(directory.metadata, |file| {
                        best.insert((q.rank(&file, &config.schema), file.id), file);
                        if best.len() > HELD {
                            best.pop_last();
                            capped = true;
                        }
                    })?;
                    warnings.extend(status.warnings(&db.name));
                    coverage.push(status);
                    let keys = best.keys().cloned().collect();
                    let held = best.into_values().map(|file| (file.id, file)).collect();
                    return Ok((Found::Keys(keys), Some(held), None, q));
                }
                let conn = db.open()?;
                conn.execute_batch("BEGIN").map_err(err)?;
                if db.version.is_none() {
                    db.name = index::read_meta(&conn)?.name;
                }
                let config = protocol::config(&conn)?;
                let q = config.parse_query(query)?;
                let schema = config.schema;
                Ok((matches(&conn, &q, &schema, stop)?, None, Some(conn), q))
            })();
            if stop() {
                return Ok(None);
            }
            match result {
                Ok((keys, held, conn, q)) => found.push((Part { db, held }, keys, conn, q)),
                Err(e) if scope.is_some() => return Err(e),
                Err(e) => warnings.push(format!("{}: {e}", db.name)),
            }
        }
        found.sort_by(|(a, ..), (b, ..)| (&a.db.name, &a.db.id).cmp(&(&b.db.name, &b.db.id)));
        let alone = found.len() == 1;
        let (mut parts, mut keys, mut open) = (vec![], vec![], vec![]);
        for (part, found, conn, q) in found {
            parts.push(part);
            keys.push(found);
            open.push((conn, q));
        }
        let mut statements: Vec<Option<Statement>> = vec![];
        for (found, (conn, q)) in keys.iter().zip(&open) {
            statements.push(match (found, conn, column(q)) {
                (Found::Walk(_), Some(conn), Some(column)) => {
                    let key = if alone { "NULL" } else { column };
                    let direction = if q.descending { "DESC" } else { "ASC" };
                    let sql = format!("SELECT {key},id FROM files ORDER BY {column} {direction},id ASC");
                    Some(conn.prepare(&sql).map_err(err)?)
                }
                _ => None,
            });
        }
        let mut streams = vec![];
        for ((found, statement), (_, q)) in keys.into_iter().zip(&mut statements).zip(&open) {
            streams.push(match (found, statement) {
                (Found::Keys(keys), _) => Stream::Keys(keys.into_iter()),
                (Found::Walk(only), Some(s)) => Stream::Walk(s.query([]).map_err(err)?, only, q),
                _ => return Err("Missing sort order".into()),
            });
        }
        let order = merge(streams, stop)?;
        Ok(order.map(|order| Listing { parts, order, capped, warnings, coverage }))
    }
}

impl Listing {
    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Whether a search without a database had more matches than it can list.
    pub fn capped(&self) -> bool {
        self.capped
    }

    /// Group by the displayed index name without fetching any file entries.
    /// Keep the search order within each name.
    pub fn sort_by_index(&mut self, descending: bool) {
        let names: Vec<_> = self.parts.iter().map(|part| part.db.name.to_lowercase()).collect();
        self.order.sort_by(|a, b| {
            let order = names[a.2 as usize].cmp(&names[b.2 as usize]);
            if descending {
                order.reverse()
            } else {
                order
            }
        });
    }

    /// Apply one presentation key per match while keeping random access by ID.
    pub fn sort_by_keys<K: Ord>(&mut self, keys: Vec<K>, descending: bool) -> Result<(), String> {
        if keys.len() != self.len() {
            return Err("Expected one sort key per search result".into());
        }
        let mut keyed: Vec<_> = keys.into_iter().zip(self.order.iter().copied()).collect();
        keyed.sort_by(|(a, _), (b, _)| if descending { b.cmp(a) } else { a.cmp(b) });
        for (place, (_, sorted)) in self.order.iter_mut().zip(keyed) {
            *place = sorted;
        }
        Ok(())
    }

    /// The entries at these places. One that was removed since is missing.
    pub fn read(&self, range: Range<usize>) -> Result<Vec<Option<Hit>>, String> {
        let places = &self.order[range.start.min(self.len())..range.end.min(self.len())];
        let mut hits = vec![None; places.len()];
        let mut by_part = BTreeMap::<u32, Vec<usize>>::new();
        for (i, place) in places.iter().enumerate() {
            by_part.entry(place.2).or_default().push(i);
        }
        for (part, rows) in by_part {
            let part = &self.parts[part as usize];
            if let Some(held) = &part.held {
                for i in rows {
                    hits[i] = held.get(&places[i].id()).map(|file| part.db.hit(file.clone()));
                }
                continue;
            }
            // An open connection would keep the index from being deleted.
            let conn = part.db.open()?;
            let mut find = conn.prepare(&format!("{COLUMNS} WHERE id=?")).map_err(err)?;
            for i in rows {
                let mut found = find.query([places[i].id() as i64]).map_err(err)?;
                if let Some(row) = found.next().map_err(err)? {
                    hits[i] = Some(part.db.hit(index::file_row(row).map_err(err)?));
                }
            }
        }
        Ok(hits)
    }

    pub fn position(&self, index: &str, id: u64) -> Option<usize> {
        let part = self.parts.iter().position(|p| p.db.id == index)? as u32;
        self.order.iter().position(|p| p.2 == part && p.id() == id)
    }
}

#[cfg(test)]
mod tests;
