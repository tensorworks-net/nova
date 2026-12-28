use crate::{
    distributed::{self, Coverage, Mode},
    index, parse_hash,
    protocol::{self, err},
    query::{Op, Query, Scalar, SearchEngine},
    FileEntry, Nova,
};
use rusqlite::{params_from_iter, types::Value, Connection};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Hit {
    pub index_id: String,
    pub index_name: String,
    /// Keep batch downloads on the searched version.
    pub version: Option<String>,
    pub file: FileEntry,
}

impl Hit {
    /// Standalone torrents have a transfer key but no index or entry number.
    pub fn is_standalone_torrent(&self) -> bool {
        self.index_id.starts_with("bittorrent:")
    }
}

#[derive(Serialize)]
pub struct SearchPage {
    pub hits: Vec<Hit>,
    pub more: bool,
    pub complete: bool,
    pub coverage: Vec<Coverage>,
    pub warnings: Vec<String>,
}

pub(crate) struct Database {
    pub node: Nova,
    light: bool,
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    path: PathBuf,
}

impl Database {
    /// Whether its records are searched one by one, as no database has them all.
    pub fn evaluates(&self, mode: Mode) -> bool {
        self.light || (mode == Mode::Verify && self.version.is_some())
    }

    pub fn hit(&self, file: FileEntry) -> Hit {
        Hit { index_id: self.id.clone(), index_name: self.name.clone(), version: self.version.clone(), file }
    }

    pub fn open(&self) -> Result<Connection, String> {
        let node = &self.node;
        match (index::open_ro(&self.path), &self.version) {
            (Err(_), Some(version)) => {
                node.fetched_index(version)?;
                index::open_ro(&self.path)
            }
            (result, _) => result,
        }
    }
}

pub(crate) const COLUMNS: &str = "SELECT name,root,size,added_at,fields,source,id,plain,files,words FROM files";

// Match the partial index predicate in sqlite_schema.sql.
const RECHECK: &str = r"SELECT id FROM files WHERE
    length(CAST(name AS BLOB)) != length(name) OR
    length(CAST(fields AS BLOB)) != length(fields) OR
    length(CAST(words AS BLOB)) != length(words) OR
    instr(fields, '\') OR instr(fields, '[[') OR instr(fields, ',[')";

fn plain(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl SearchEngine for Connection {
    fn scan(&self, q: &Query, k: usize, visit: &mut dyn FnMut(FileEntry)) -> Result<(), String> {
        let mut conditions = vec![];
        let mut args: Vec<Value> = vec![];
        for p in &q.filters {
            if !matches!(p.field.as_str(), "id" | "size" | "added_at") {
                continue;
            }
            let op = match p.op {
                Op::Ge => ">=",
                Op::Gt => ">",
                Op::Lt => "<",
                Op::Le => "<=",
                Op::Eq | Op::Prefix | Op::Contains => "=",
                Op::Between(_) => ">=",
            };
            let n = match p.value {
                Scalar::Int(i) => i,
                Scalar::Uint(u) if u <= i64::MAX as u64 => u as i64,
                _ => continue,
            };
            conditions.push(format!("{} {op} ?", p.field));
            args.push(n.into());
        }
        if !q.words.is_empty() && q.filters.is_empty() && q.sort == "name" && !q.descending && k <= 128 {
            let mut stmt = self.prepare(&format!("{COLUMNS} ORDER BY folded_name,id LIMIT 128")).map_err(err)?;
            let mut page = Vec::new();
            for row in stmt.query_map([], index::file_row).map_err(err)? {
                let f = row.map_err(err)?;
                if q.matches(&f, &Default::default()) {
                    page.push(f);
                    if page.len() == k {
                        page.into_iter().for_each(visit);
                        return Ok(());
                    }
                }
            }
        }
        if !conditions.iter().any(|c| c == "id = ?") {
            let terms: Vec<_> = q.words.iter().filter(|w| plain(w)).map(|w| format!("{w}*")).collect();
            if !terms.is_empty() {
                conditions
                    .push(format!("id IN (SELECT docid FROM files_fts WHERE files_fts MATCH ? UNION ALL {RECHECK})"));
                args.push(terms.join(" ").into());
            }
            for p in &q.filters {
                let Scalar::Text(value) = &p.value else { continue };
                let key = p.field.strip_prefix("fields.").unwrap_or(&p.field);
                if !plain(value) || key.contains('.') || matches!(p.field.as_str(), "id" | "name" | "size" | "added_at")
                {
                    continue;
                }
                let (op, pattern) = match p.op {
                    Op::Eq => ("=", value.clone()),
                    Op::Prefix => ("LIKE", format!("{value}%")),
                    Op::Contains => ("LIKE", format!("%{value}%")),
                    _ => continue,
                };
                conditions.push(format!(
                    "id IN (SELECT file_id FROM file_fields WHERE key=? AND value {op} ? UNION ALL {RECHECK})"
                ));
                args.extend([Value::Text(key.into()), Value::Text(pattern)]);
            }
        }
        let mut sql = COLUMNS.to_owned();
        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "))
        }
        if q.words.is_empty() && q.filters.is_empty() {
            let column = match q.sort.as_str() {
                "name" => Some("folded_name"),
                "id" => Some("id"),
                "size" => Some("size"),
                _ => None,
            };
            if let Some(column) = column {
                let direction = if q.descending { "DESC" } else { "ASC" };
                sql.push_str(&format!(" ORDER BY {column} {direction},id ASC LIMIT ?"));
                args.push(i64::try_from(k).map_err(err)?.into());
            }
        }
        let mut stmt = self.prepare(&sql).map_err(err)?;
        for row in stmt.query_map(params_from_iter(args), index::file_row).map_err(err)? {
            visit(row.map_err(err)?)
        }
        Ok(())
    }
}

impl Nova {
    pub(crate) fn databases(&self, scope: Option<&str>) -> Result<Vec<Database>, String> {
        let mut dbs = Vec::new();
        for node in self.scopes() {
            node.add_databases(scope, &mut dbs)?;
        }
        if dbs.is_empty() && scope.is_some() {
            return Err("Index not found.".into());
        }
        dbs.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Ok(dbs)
    }

    fn add_databases(&self, scope: Option<&str>, dbs: &mut Vec<Database>) -> Result<(), String> {
        if scope.is_none_or(index::is_local_index_id) {
            for (id, path) in index::local_indexes(&self.dir) {
                if scope.is_some_and(|s| s != id) {
                    continue;
                }
                let name = id.clone();
                dbs.push(Database { node: self.clone(), id, path, name, version: None, light: false });
            }
        }
        if scope.is_none_or(|id| !index::is_local_index_id(id)) {
            for k in index::known_indexes(&self.dir)? {
                if scope.is_some_and(|id| id != k.index_id) {
                    continue;
                }
                parse_hash(&k.version).ok_or("Invalid stored version hash")?;
                // Storage-only subscriptions do not count as failed searches.
                if self.index_access(&k.index_id).is_ok_and(|a| !a.readable) {
                    if scope.is_some() {
                        return Err(crate::access::NO_KEY.into());
                    }
                    continue;
                }
                dbs.push(Database {
                    node: self.clone(),
                    light: k.light,
                    id: k.index_id,
                    name: k.name,
                    path: index::fetched_file(&self.dir, &k.version),
                    version: Some(k.version),
                });
            }
        }
        Ok(())
    }

    pub fn search(&self, scope: Option<&str>, query: &str, limit: usize, offset: usize) -> Result<SearchPage, String> {
        self.search_mode(scope, query, limit, offset, Mode::Local)
    }

    pub fn search_mode(
        &self,
        scope: Option<&str>,
        query: &str,
        limit: usize,
        offset: usize,
        mode: Mode,
    ) -> Result<SearchPage, String> {
        self.search_at(scope, query, limit, offset, mode, None)
    }

    pub fn search_at(
        &self,
        scope: Option<&str>,
        query: &str,
        limit: usize,
        offset: usize,
        mode: Mode,
        expected: Option<&str>,
    ) -> Result<SearchPage, String> {
        if !(1..=1000).contains(&limit) || offset > crate::MAX_SEARCH_OFFSET {
            return Err(format!("Limit must be 1–1000 and offset at most {}", crate::MAX_SEARCH_OFFSET));
        }
        let k = offset + limit + 1;
        let mut best = BTreeMap::new();
        let mut warnings = Vec::new();
        let mut coverage = vec![];
        let dbs = self.databases(scope)?;
        if let Some(version) = expected {
            if scope.is_none() || dbs.len() != 1 || dbs[0].version.as_deref() != Some(version) {
                return Err("Dataset version changed. Start a new search from the first page.".into());
            }
        }
        for mut db in dbs {
            let result = (|| -> Result<(), String> {
                if db.evaluates(mode) {
                    let version = db.version.as_ref().unwrap();
                    let (d, config) = protocol::catalog(&db.node.files, version)?;
                    // Keep encrypted queries on the reader.
                    let mode = if mode == Mode::Distributed && config.reader.encrypted() { Mode::Verify } else { mode };
                    let q = config.parse_query(query)?;
                    let plan = distributed::Plan {
                        files: &db.node.files,
                        peers: if mode == Mode::Local { vec![] } else { self.addresses() },
                        mode,
                        version: parse_hash(version).ok_or("Bad version")?,
                        query: &q,
                        config: &config,
                        k,
                    };
                    let order = std::sync::Arc::new((db.name.clone(), db.id.clone()));
                    let status = plan.run(d.metadata, |file| {
                        best.insert((q.rank(&file, &config.schema), order.clone(), file.id), db.hit(file));
                        if best.len() > k {
                            best.pop_last();
                        }
                    })?;
                    warnings.extend(status.warnings(&db.name));
                    coverage.push(status)
                } else {
                    let conn = db.open()?;
                    let tx = conn.unchecked_transaction().map_err(err)?;
                    if db.version.is_none() {
                        db.name = index::read_meta(&tx)?.name;
                    }
                    let order = std::sync::Arc::new((db.name.clone(), db.id.clone()));
                    let config = protocol::config(&tx)?;
                    let q = config.parse_query(query)?;
                    for f in tx.search(&q, &config.schema, k)? {
                        best.insert((q.rank(&f, &config.schema), order.clone(), f.id), db.hit(f));
                        if best.len() > k {
                            best.pop_last();
                        }
                    }
                    if let Some(v) = &db.version {
                        let total =
                            tx.query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0)).map_err(err)? as u64;
                        coverage.push(Coverage { version: v.clone(), total, evaluated: total, ..Default::default() });
                    }
                }
                Ok(())
            })();
            if let Err(e) = result {
                if scope.is_some() {
                    return Err(e);
                }
                warnings.push(format!("{}: {e}", db.name))
            }
        }
        let more = best.len() > offset + limit;
        let hits = best.into_values().skip(offset).take(limit).collect();
        Ok(SearchPage { hits, more, complete: warnings.is_empty(), warnings, coverage })
    }

    /// A file whose record is on this device.
    pub(crate) fn stored_file(&self, id: &str, file_id: u64) -> Result<Option<Hit>, String> {
        if self.databases(Some(id))?.iter().any(|db| db.light) {
            return Ok(None);
        }
        self.file(id, file_id).map(Some)
    }

    pub fn file(&self, id: &str, file_id: u64) -> Result<Hit, String> {
        let mut db = self.databases(Some(id))?.remove(0);
        if db.light {
            let version = db.version.as_ref().ok_or("Missing subscription version")?;
            let files = &db.node.files;
            let (d, config) = protocol::catalog(files, version)?;
            let v = parse_hash(version).ok_or("Invalid version")?;
            let peers = files.routes.order(v, false, "", None, &self.addresses());
            let mut fetch = crate::net::Fetcher::planned(files.clone(), peers).routed(v);
            let key = protocol::file_key(file_id);
            let items = distributed::locate(&mut fetch, d.metadata, &key[..protocol::MAX_DEPTH], false)?;
            let item = items
                .iter()
                .find(|item| matches!(item,protocol::Item::File{id,..} if *id==file_id))
                .ok_or("No such file")?;
            return Ok(db.hit(distributed::read(&mut fetch, item, &config)?));
        }
        let c = db.open()?;
        if db.version.is_none() {
            db.name = index::read_meta(&c)?.name;
        }
        let row = c
            .query_row(
                &format!("{COLUMNS} WHERE id=?"),
                [i64::try_from(file_id).map_err(|_| "Invalid file id")?],
                index::file_row,
            )
            .map_err(|e| format!("File {file_id}: {e}"))?;
        Ok(db.hit(row))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn candidate_filters_match_portable_search() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.sqlite");
        index::create(&path, "search").unwrap();
        let files = (0..300)
            .map(|i| {
                let (name, tag) = match i % 6 {
                    0 => ("a Kelvin", json!("Kelvin")),
                    1 => ("a file", json!(["other", ["Kelvin"]])),
                    2 => ("a file", json!("Kelvin\nBlue")),
                    3 => ("a file", json!(["other", "KELVIN"])),
                    4 => ("a file", json!("blue")),
                    _ => ("a file", json!(null)),
                };
                let fields = json!({"tag":tag,"nested":{"key":"kelvin"},"name":"text","and":"query"});
                let mut file = index::NewFile::native(name, [0; 32], 1, fields.as_object().unwrap().clone());
                if i % 7 == 0 {
                    let words = if i % 2 == 0 { "disc zebra" } else { "\u{212a}elvin zebra" }.into();
                    file.root = None;
                    file.files = Some(index::Folder { count: 1, size: 1, root: "00".repeat(32), plain: None, words });
                }
                file
            })
            .collect::<Vec<_>>();
        index::add_files(&path, &files).unwrap();
        let c = index::open_ro(&path).unwrap();
        let rows =
            c.prepare(COLUMNS).unwrap().query_map([], index::file_row).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let schema = Default::default();
        for query in [
            "absentword",
            "a",
            "blue",
            "kelv",
            "zeb",
            "zebra kelvin",
            "disc sort:size",
            "a blue",
            "and",
            "a sort:id-desc",
            "tag:kel",
            "tag=kelvin",
            "fields.tag:blue",
            "fields.name:text",
            "nested.key:kel",
            "tag:kel id>20",
            "a tag:ke sort:size-desc",
        ] {
            let q = Query::parse(query, &schema).unwrap();
            for k in [1, 21, 128, 500] {
                let ids = |v: Vec<FileEntry>| v.into_iter().map(|f| f.id).collect::<Vec<_>>();
                assert_eq!(
                    ids(c.search(&q, &schema, k).unwrap()),
                    ids(rows.search(&q, &schema, k).unwrap()),
                    "{query}, k={k}"
                );
            }
        }
    }

    /// Names, values and queries that have caused trouble in search engines, combined at random.
    struct Dice(rand::rngs::StdRng);
    impl Dice {
        fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[rand::Rng::gen_range(&mut self.0, 0..from.len())]
        }
        fn number(&mut self, below: u64) -> u64 {
            rand::Rng::gen_range(&mut self.0, 0..below)
        }
        fn name(&mut self) -> String {
            let words = [
                "Report",
                "report_final",
                "ÉCOLE",
                "école",
                "\u{212a}elvin",
                "straße",
                "STRASSE",
                "\u{130}stanbul",
                "日本語",
                "a",
                "AND",
                "NOT",
                "near",
                "2024",
                "v1.2.3",
                "O'Brien",
                "100%",
                "x\\y",
                "\"quoted\"",
                "naïve",
                "e\u{301}t",
                "–",
            ];
            let n = 1 + self.number(4);
            (0..n).map(|_| self.pick(&words)).collect::<Vec<_>>().join(self.pick(&[" ", "_", "-", ".", ""]))
        }
        fn value(&mut self) -> serde_json::Value {
            match self.number(9) {
                0 => json!(self.number(5)),
                1 => json!(-(self.number(3) as i64) - 1),
                2 => json!(self.number(8) as f64 / 2.),
                3 => json!(self.number(2) == 0),
                4 => json!(["2024-01-31", "2024-02-01"][self.number(2) as usize]),
                5 => json!([self.name(), [self.name()], self.number(3)]),
                6 => json!({"deep": self.name()}),
                7 => json!(null),
                _ => json!(self.name()),
            }
        }
        fn file(&mut self, i: u64) -> index::NewFile {
            let mut fields = serde_json::Map::new();
            for key in ["tag", "year", "Mixed"] {
                if self.number(3) > 0 {
                    fields.insert(key.into(), self.value());
                }
            }
            let root = *blake3::hash(&i.to_be_bytes()).as_bytes();
            index::NewFile::native(&self.name(), root, 1 + self.number(40), fields)
        }
        fn query(&mut self) -> String {
            let mut parts = vec![];
            for _ in 0..1 + self.number(3) {
                let text = self.name().replace(['"', ' '], "");
                let start: String = text.chars().take(1 + self.number(6) as usize).collect();
                let key =
                    self.pick(&["tag", "fields.tag", "year", "Mixed", "tag.deep", "name", "size", "id", "absent"]);
                let op = self.pick(&[":", "=", "<", ">", "<=", ">="]);
                parts.push(match self.number(7) {
                    0 | 1 => text,
                    2 => start,
                    3 => format!("{key}{op}{}", self.number(20)),
                    4 => format!("{key}:{}..{}", self.number(9), 9 + self.number(30)),
                    5 => format!("tag{op}2024-01-31"),
                    _ => format!("{key}{op}\"{start}\""),
                });
            }
            if self.number(2) == 0 {
                let key = self.pick(&["name", "size", "id", "tag", "year", "absent"]);
                parts.push(format!("sort:{key}{}", self.pick(&["", "-asc", "-desc"])));
            }
            parts.join(" ")
        }
    }

    #[test]
    fn every_way_to_search_gives_the_same_answer() {
        let mut dice = Dice(rand::SeedableRng::seed_from_u64(7));
        let home = tempfile::tempdir().unwrap();
        let open = |name: &str| Nova::open(home.path().join(name)).unwrap();
        let owner = open("owner");
        owner.generate_key("K", None).unwrap();
        let id = owner.create_index("Shared").unwrap().id;
        let files: Vec<_> = (0..700).map(|i| dice.file(i)).collect();
        let path = owner.databases(Some(&id)).unwrap().remove(0).path;
        index::add_files(&path, &files).unwrap();
        let v = owner.publish(&id, "K", None).unwrap();
        let rows: Vec<_> = {
            let c = index::open_ro(&path).unwrap();
            let mut all = c.prepare(COLUMNS).unwrap();
            let rows = all.query_map([], index::file_row).unwrap().collect::<Result<_, _>>().unwrap();
            rows
        };
        let server = owner.serve_direct().unwrap();
        let reader = |name: &str| {
            let mut node = open(name);
            node.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
            node
        };
        let (mirror, light) = (reader("mirror"), reader("light"));
        mirror.fetch(&v.index_id, Some(&v.signer), |_, _| {}).unwrap();
        light.fetch_light(&v.index_id, Some(&v.signer)).unwrap();
        let mut found = 0;
        for i in 0..400 {
            let text = dice.query();
            let Ok(q) = Query::parse(&text, &Default::default()) else { continue };
            let (limit, offset) = (1 + dice.number(60) as usize, dice.number(20) as usize);
            let all = rows.search(&q, &Default::default(), limit + offset).unwrap();
            let want: Vec<_> = all.iter().skip(offset).map(|f| f.id).collect();
            found += want.len();
            let ways: &[(&Nova, &str, Mode)] = &[
                (&owner, &id, Mode::Local),
                (&mirror, &v.index_id, Mode::Local),
                (&light, &v.index_id, Mode::Distributed),
                (&light, &v.index_id, Mode::Verify),
            ];
            // The last two go over the network, so they get fewer queries.
            for (node, id, mode) in &ways[..if i % 10 == 0 { 4 } else { 2 }] {
                let page = node.search_mode(Some(id), &text, limit, offset, *mode).unwrap();
                let got: Vec<_> = page.hits.iter().map(|h| h.file.id).collect();
                assert_eq!(got, want, "{text} by {mode:?}, {limit} from {offset}, {:?}", page.warnings);
            }
        }
        assert!(found > 300, "{found}");
    }
}
